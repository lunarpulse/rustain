//! The record layer of a post's per-member outcome (AD-2805, ADR-28-1-05) and the head
//! statements behind it.
//!
//! For each member the outcome of an entry is `stored` when that member's own head statement
//! covers it, `refused(reason)` when that member signed a `refused` entry for it (this wins),
//! and `pending` otherwise. Nothing here counts members or builds a fraction: the only question
//! the module answers is "what does *this* member's evidence say about *this* entry". A
//! forwarder's signature is never a member's evidence, and `stored` means "on that member's
//! machine", never "read" or "delivered to a model".
//!
//! A head statement is `{room, attester, key, heads, at_ms, sig}` signed under
//! `rustain.room.heads.`. It covers an entry when the attested head of the entry's feed has a
//! `seq` at or above the entry's and the chain this host holds from that head back contains it
//! ([`covering`]).
//!
//! Statements are ranked by position, never by the clock: a copy only grows, so a statement
//! replaces a held one of the same attester when, for every feed the held one names, it names an
//! equal or higher position ([`VerifiedHeads::replaces`]). An old statement therefore changes
//! nothing, a statement with a far-future `at_ms` is no better than its positions, and what a
//! member once attested as stored stays stored.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::fold::VerifiedSet;
use super::object::{
    EntryHash, Hash32, ObjectError, RefusalReason, RoomId, canonical, decode_fixed, invalid,
    preimage,
};
use super::profile::MAX_FEED_ENTRIES;
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

/// Domain prefix of a head statement signature.
pub const HEADS_DOMAIN: &[u8] = b"rustain.room.heads.";
/// Heads one statement may carry: one per feed, and a room has at most this many feeds in play.
pub const MAX_HEAD_REFS: usize = 64;
// A statement must be able to name the feed of every membership a room can ever have.
const _: () = assert!(super::profile::MAX_MEMBERSHIPS <= MAX_HEAD_REFS);
/// One head statement, in bytes.
pub const MAX_HEADS_BYTES: usize = 16 * 1024;

/// The head of one feed as the attester holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadRef {
    pub author: PeerId,
    pub membership: Hash32,
    pub seq: u64,
    pub entry: EntryHash,
}

impl HeadRef {
    fn sort_key(&self) -> (&str, Hash32) {
        (self.author.as_str(), self.membership)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    room: RoomId,
    attester: PeerId,
    key: String,
    heads: Vec<HeadRef>,
    at_ms: u64,
    sig: Option<String>,
}

/// A signed head statement: canonical bytes and their hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedHeads {
    bytes: Vec<u8>,
    hash: Hash32,
}

impl SignedHeads {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn hash(&self) -> Hash32 {
        self.hash
    }
}

/// A head statement whose encoding, bounds, key and signature were checked. Only
/// [`verify_heads`] makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedHeads {
    signed: SignedHeads,
    room: RoomId,
    attester: PeerId,
    heads: Vec<HeadRef>,
    at_ms: u64,
}

impl VerifiedHeads {
    #[must_use]
    pub fn room(&self) -> &RoomId {
        &self.room
    }

    #[must_use]
    pub fn attester(&self) -> &PeerId {
        &self.attester
    }

    #[must_use]
    pub fn refs(&self) -> &[HeadRef] {
        &self.heads
    }

    /// The attester's wall clock: it only orders one attester's statements.
    #[must_use]
    pub fn at_ms(&self) -> u64 {
        self.at_ms
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.signed.as_bytes()
    }

    #[must_use]
    pub fn hash(&self) -> Hash32 {
        self.signed.hash
    }

    /// Whether this statement names, for every feed `older` names, an equal or higher
    /// position. Two heads at one `seq` are equal only when they are one entry: a fork is not
    /// a position the other statement reaches.
    pub(super) fn reaches(&self, older: &Self) -> bool {
        older.heads.iter().all(|old| {
            self.heads.iter().any(|new| {
                new.author == old.author
                    && new.membership == old.membership
                    && (new.seq > old.seq || (new.seq == old.seq && new.entry == old.entry))
            })
        })
    }

    /// Whether this statement takes the place of `older`, a statement of the same attester:
    /// it reaches every position `older` names and, when `older` reaches it back too (the
    /// same positions), it has the greater hash, so the choice never depends on arrival order.
    pub(super) fn replaces(&self, older: &Self) -> bool {
        self.reaches(older) && (!older.reaches(self) || self.signed.hash > older.signed.hash)
    }
}

/// Whether `heads` covers `entry` (AD-2805): the attested head of the entry's feed is at or
/// above the entry and the chain held in `set` from that head back reaches it. The chain is
/// followed by `prev` hash, so a fork's other branch is not mistaken for the entry's own.
///
/// An entry `set` does not hold is covered by nothing.
#[must_use]
pub fn covering(heads: &VerifiedHeads, set: &VerifiedSet, entry: EntryHash) -> bool {
    let Some(target) = set.get(&entry) else {
        return false;
    };
    let feed = target.feed_key();
    let seq = target.entry().seq;
    heads
        .heads
        .iter()
        .filter(|head| {
            head.author == feed.author && head.membership == feed.membership && head.seq >= seq
        })
        .any(|tip| {
            let mut at = tip.entry;
            loop {
                if at == entry {
                    return true;
                }
                let Some(held) = set.get(&at) else {
                    return false;
                };
                let step = held.entry();
                if step.seq <= seq {
                    return false;
                }
                match step.prev {
                    Some(prev) => at = prev,
                    None => return false,
                }
            }
        })
}

fn check(heads: &[HeadRef]) -> Result<(), ObjectError> {
    if heads.len() > MAX_HEAD_REFS {
        return Err(invalid("heads", "more than the head bound"));
    }
    if !heads
        .windows(2)
        .all(|pair| pair[0].sort_key() < pair[1].sort_key())
    {
        return Err(invalid("heads", "not strictly ascending by feed"));
    }
    if heads.iter().any(|head| head.seq >= MAX_FEED_ENTRIES) {
        return Err(invalid("heads", "a head is beyond the feed bound"));
    }
    Ok(())
}

/// Sign a head statement for `room` over `heads`, in any order, with `signer` as attester.
///
/// # Errors
///
/// Two heads name one feed, a bound is broken, or the statement is above the size bound.
pub fn sign_heads(
    signer: &AgentSigner,
    room: RoomId,
    mut heads: Vec<HeadRef>,
    at_ms: u64,
) -> Result<SignedHeads, ObjectError> {
    heads.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    check(&heads)?;
    let identity = signer.identity();
    let mut wire = Wire {
        room,
        attester: identity.peer_id.clone(),
        key: URL_SAFE_NO_PAD.encode(&identity.public_key),
        heads,
        at_ms,
        sig: None,
    };
    let signature = signer.sign_detached(&preimage(HEADS_DOMAIN, &canonical(&wire)?));
    wire.sig = Some(URL_SAFE_NO_PAD.encode(signature.as_bytes()));
    let bytes = canonical(&wire)?;
    if bytes.len() > MAX_HEADS_BYTES {
        return Err(ObjectError::TooLarge {
            size: bytes.len(),
            limit: MAX_HEADS_BYTES,
        });
    }
    let hash = Hash32::of(&bytes);
    Ok(SignedHeads { bytes, hash })
}

/// Verify received head statement bytes: size, canonical encoding, bounds, that the key derives
/// the attester, and the signature.
///
/// # Errors
///
/// Any of the above fails. The size is judged before anything is parsed.
pub fn verify_heads(bytes: &[u8]) -> Result<VerifiedHeads, ObjectError> {
    if bytes.len() > MAX_HEADS_BYTES {
        return Err(ObjectError::TooLarge {
            size: bytes.len(),
            limit: MAX_HEADS_BYTES,
        });
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ObjectError::Malformed)?;
    let mut wire: Wire = serde_json::from_value(value).map_err(|_| ObjectError::Malformed)?;
    if canonical(&wire)? != bytes {
        return Err(ObjectError::Noncanonical);
    }
    let signature_text = wire.sig.take().ok_or(ObjectError::Unsigned)?;
    let unsigned = canonical(&wire)?;
    let public_key: [u8; 32] = decode_fixed(&wire.key)?;
    if !wire.attester.matches_public_key(&public_key) {
        return Err(ObjectError::KeyNotAuthor);
    }
    check(&wire.heads)?;
    let signature: [u8; 64] = decode_fixed(&signature_text)?;
    VerifyingKey::from_bytes(&public_key)
        .map_err(|_| ObjectError::BadSignature)?
        .verify_strict(
            &preimage(HEADS_DOMAIN, &unsigned),
            &Signature::from_bytes(&signature),
        )
        .map_err(|_| ObjectError::BadSignature)?;
    Ok(VerifiedHeads {
        signed: SignedHeads {
            bytes: bytes.to_vec(),
            hash: Hash32::of(bytes),
        },
        room: wire.room,
        attester: wire.attester,
        heads: wire.heads,
        at_ms: wire.at_ms,
    })
}

/// One member's evidence about one entry. There is no aggregate of these: a surface shows each
/// member's own outcome and never a count or a fraction (E28-FR-06).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordOutcome {
    /// Nothing from that member yet. Not a failure.
    Pending,
    /// That member's head statement covers the entry.
    Stored,
    /// That member signed a `refused` entry for it; this wins over `Stored`.
    Refused(RefusalReason),
}

/// Where a projected entry sits in its feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Link {
    pub feed: usize,
    pub seq: u64,
    pub prev: Option<EntryHash>,
}

/// What the fold keeps for the record layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Evidence {
    links: BTreeMap<EntryHash, Link>,
    /// Per member: the head entries of its statement that this host holds and that are what the
    /// statement says they are.
    attested: BTreeMap<PeerId, Vec<EntryHash>>,
    /// Per (entry, attester): the first valid `refused` in room order.
    refused: BTreeMap<(EntryHash, PeerId), (RefusalReason, EntryHash)>,
    /// Per feed number: the `seq` at which it forked. Below it the chain is unique.
    forks: Vec<Option<u64>>,
}

impl Evidence {
    pub(super) fn new(
        links: BTreeMap<EntryHash, Link>,
        attested: BTreeMap<PeerId, Vec<EntryHash>>,
        refused: BTreeMap<(EntryHash, PeerId), (RefusalReason, EntryHash)>,
        forks: Vec<Option<u64>>,
    ) -> Self {
        Self {
            links,
            attested,
            refused,
            forks,
        }
    }

    fn refusal(&self, entry: &EntryHash, peer: &PeerId) -> Option<RefusalReason> {
        self.refused
            .get(&(*entry, peer.clone()))
            .map(|&(reason, _)| reason)
    }

    /// Whether a head of `peer`'s statement reaches `entry` along its feed's chain.
    fn covered(&self, entry: &EntryHash, peer: &PeerId) -> bool {
        let (Some(target), Some(tips)) = (self.links.get(entry), self.attested.get(peer)) else {
            return false;
        };
        let below_fork = self
            .forks
            .get(target.feed)
            .copied()
            .flatten()
            .is_none_or(|at| target.seq < at);
        tips.iter().any(|tip| {
            let mut at = *tip;
            if below_fork {
                // The chain below a feed's fork is unique: one comparison answers it.
                return self
                    .links
                    .get(tip)
                    .is_some_and(|link| link.feed == target.feed && link.seq >= target.seq);
            }
            loop {
                let Some(link) = self.links.get(&at) else {
                    return false;
                };
                if link.feed != target.feed || link.seq < target.seq {
                    return false;
                }
                if link.seq == target.seq {
                    return at == *entry;
                }
                match link.prev {
                    Some(prev) => at = prev,
                    None => return false,
                }
            }
        })
    }
}

/// What `peer`'s own evidence says about `entry` in `projection` (AD-2805, record layer).
///
/// A peer that is not a member, and an entry the projection does not hold, give `Pending`.
#[must_use]
pub fn record_outcome(
    projection: &super::fold::Projection,
    entry: EntryHash,
    peer: PeerId,
) -> RecordOutcome {
    let evidence = projection.evidence();
    if let Some(reason) = evidence.refusal(&entry, &peer) {
        RecordOutcome::Refused(reason)
    } else if evidence.covered(&entry, &peer) {
        RecordOutcome::Stored
    } else {
        RecordOutcome::Pending
    }
}
