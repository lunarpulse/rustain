//! Signed room objects (AD-2811, ADR-28-1-06): identifiers, the room entry and its bodies.
//!
//! An entry is signed as `prefix ‖ 0x01 ‖ u64be(len(S)) ‖ S`, where `S` is its canonical compact
//! sorted-key JSON with `sig: null`. A host refuses an object whose received bytes differ from
//! its canonical serialization, so there is exactly one valid encoding of each entry; a
//! duplicate field collapses on parse and fails that comparison too. The entry hash, and for
//! the genesis the room ID, is the SHA-256 of the signed bytes without the storage line feed.
//!
//! The entry names its author's public key (`key`): the `PeerId` is a hash of it, so a
//! forwarded entry could not be verified without it. The key must derive the author.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::product::{MAX_PRODUCT_BYTES, MAX_TOUCHED_PATHS, Product};
use super::profile::{
    Kind, MAX_CHAT_TEXT_WIRE_BYTES, MAX_COVERS, MAX_DOMAIN_BYTES, MAX_ENTRY_BYTES,
    MAX_ITEM_TITLE_BYTES, MAX_NAME_BYTES, MAX_NAMES, MAX_NOTE_BYTES, MAX_PATH_BYTES,
    MAX_REASON_BYTES, MAX_RESOLVES, MAX_SUMMARY_BYTES, MAX_TOPIC_BYTES, Profile,
};
use crate::adapters::cli::session::work_record::is_display_control;
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

/// Domain prefix of a room entry signature.
pub const ENTRY_DOMAIN: &[u8] = b"rustain.room.entry.";
/// Domain prefix of an acceptance statement signature.
pub const ACCEPT_DOMAIN: &[u8] = b"rustain.room.accept.";
/// Domain of a terms digest. The digest is not signed by itself; the domain keeps it apart from
/// every other hash in a room.
const TERMS_DOMAIN: &[u8] = b"rustain.room.terms.";

/// Bytes of one descriptor text field (agent name, domain, operator label).
pub const MAX_LABEL_BYTES: usize = 40;
/// Bytes of a home relay URL.
const MAX_RELAY_BYTES: usize = 256;
/// Versions one descriptor may list.
const MAX_SUPPORTED_VERSIONS: usize = 16;

/// Why an object was refused. No variant carries received text.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ObjectError {
    #[error("entry is {size} bytes; the limit is {limit}")]
    TooLarge { size: usize, limit: usize },
    #[error("entry is not well-formed")]
    Malformed,
    #[error("entry has a field this version does not define")]
    UnknownField,
    #[error("entry lacks a field")]
    MissingField,
    #[error("entry bytes are not the canonical encoding")]
    Noncanonical,
    #[error("entry kind is not in the room's profile")]
    UnknownKind,
    #[error("room protocol version {0} is not implemented")]
    UnsupportedVersion(u16),
    #[error("the signer is not the entry's author")]
    SignerNotAuthor,
    #[error("the entry's key does not belong to its author")]
    KeyNotAuthor,
    #[error("hash is not 64 lowercase hex characters")]
    BadHash,
    #[error("entry is not signed")]
    Unsigned,
    #[error("signature does not verify")]
    BadSignature,
    #[error("{field}: {reason}")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
}

pub(super) fn invalid(field: &'static str, reason: &'static str) -> ObjectError {
    ObjectError::Invalid { field, reason }
}

/// A SHA-256 digest, written as 64 lowercase hex characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Hash32([u8; 32]);

/// Why a stored or offered entry is refused as a record fact (`refused` entries, AD-2805). A
/// closed set: the reason is never free text from the sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// An acceptance arrived after the invite's 24 hours (judged by the inviter's host).
    Expired,
    /// The terms changed after the acceptance was signed.
    TermsChanged,
    RoomFull,
    NotAuthority,
    /// The sender is not a current member.
    NotMember,
    /// The sender was removed.
    Removed,
    /// The sender left.
    Left,
}

impl Hash32 {
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// # Errors
    ///
    /// `text` is not exactly 64 characters of `0-9a-f`.
    pub fn parse(text: &str) -> Result<Self, ObjectError> {
        if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(ObjectError::BadHash);
        }
        let mut out = [0u8; 32];
        hex::decode_to_slice(text, &mut out).map_err(|_| ObjectError::BadHash)?;
        Ok(Self(out))
    }
}

impl fmt::Debug for Hash32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Display for Hash32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for Hash32 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Hash32 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

macro_rules! hash_newtype {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Hash32);

        impl $name {
            #[must_use]
            pub fn from_hash(hash: Hash32) -> Self {
                Self(hash)
            }

            #[must_use]
            pub fn as_hash(&self) -> &Hash32 {
                &self.0
            }

            #[must_use]
            pub fn to_hex(&self) -> String {
                self.0.to_hex()
            }

            /// # Errors
            ///
            /// `text` is not exactly 64 characters of `0-9a-f`.
            pub fn parse(text: &str) -> Result<Self, ObjectError> {
                Hash32::parse(text).map(Self)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

hash_newtype!(
    /// The room ID: the SHA-256 of the signed genesis entry.
    RoomId
);
hash_newtype!(
    /// The SHA-256 of one signed entry.
    EntryHash
);

/// One append-only chain: an author and a membership. The membership key is the room ID for the
/// creator's feed and the join entry hash for every other member's feed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FeedKey {
    pub author: PeerId,
    pub membership: Hash32,
}

impl FeedKey {
    #[must_use]
    pub fn creator(author: PeerId, room: &RoomId) -> Self {
        Self {
            author,
            membership: *room.as_hash(),
        }
    }

    #[must_use]
    pub fn member(author: PeerId, join: &EntryHash) -> Self {
        Self {
            author,
            membership: *join.as_hash(),
        }
    }

    /// `<peer-id>.<membership>.jsonl`, the feed's file name in the store.
    #[must_use]
    pub fn file_name(&self) -> String {
        format!("{}.{}.jsonl", self.author, self.membership)
    }

    /// The key a feed file name spells; `None` for any other name.
    #[must_use]
    pub fn parse_file_name(name: &str) -> Option<Self> {
        let stem = name.strip_suffix(".jsonl")?;
        let (author, membership) = stem.split_once('.')?;
        Some(Self {
            author: PeerId::parse(author).ok()?,
            membership: Hash32::parse(membership).ok()?,
        })
    }
}

/// A room or own-limit budget: tokens and/or cost in USD micros, each positive when set and at
/// least one set (AD-2807).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub tokens: Option<u64>,
    pub cost_micros: Option<u64>,
}

impl Budget {
    pub(super) fn check(&self, field: &'static str) -> Result<(), ObjectError> {
        if self.tokens.is_none() && self.cost_micros.is_none() {
            return Err(invalid(field, "sets no dimension"));
        }
        if self.tokens == Some(0) || self.cost_micros == Some(0) {
            return Err(invalid(field, "a dimension is zero"));
        }
        Ok(())
    }
}

/// The host's attributable claim about its member (AD-2803, AD-2814). Never local authority
/// over another host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberDescriptor {
    pub agent_name: String,
    pub domain: String,
    pub operator_label: String,
    pub home_relay: Option<String>,
    pub own_limit: Budget,
    pub supported_versions: Vec<u16>,
}

impl MemberDescriptor {
    fn check(&self, field: &'static str, version: u16) -> Result<(), ObjectError> {
        label(field, &self.agent_name, MAX_LABEL_BYTES, false)?;
        label(field, &self.domain, MAX_LABEL_BYTES, false)?;
        label(field, &self.operator_label, MAX_LABEL_BYTES, false)?;
        if let Some(relay) = &self.home_relay {
            label(field, relay, MAX_RELAY_BYTES, false)?;
        }
        self.own_limit.check(field)?;
        let versions = &self.supported_versions;
        if versions.is_empty()
            || versions.len() > MAX_SUPPORTED_VERSIONS
            || !versions.windows(2).all(|pair| pair[0] < pair[1])
            || !versions.contains(&version)
        {
            return Err(invalid(
                field,
                "supported versions are not a short ascending list holding the room's",
            ));
        }
        Ok(())
    }
}

/// Characters that draw nothing or reorder what is drawn. The repository's own display rule
/// (`is_display_control`: soft hyphen, bidirectional and zero-width controls, separators,
/// invisible operators, interlinear marks, the byte order mark) plus the blank letters that
/// pass for text: Hangul fillers and the Mongolian vowel separator.
fn hidden(c: char) -> bool {
    is_display_control(c)
        || matches!(
            c,
            '\u{115F}' | '\u{1160}' | '\u{180E}' | '\u{3164}' | '\u{FFA0}'
        )
}

fn bidirectional(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn label_reason(text: &str, max_bytes: usize) -> Result<(), &'static str> {
    if text.len() > max_bytes {
        return Err("text is too long");
    }
    if text.chars().any(|c| c.is_control() || hidden(c)) {
        return Err("text has a control, invisible or bidirectional character");
    }
    if !text.chars().any(|c| !c.is_whitespace()) {
        return Err("text has no visible character");
    }
    Ok(())
}

/// The one rule for every signed one-line label (room name, topic, agent name, domain,
/// operator label, relay): at most `max_bytes`, no control, zero-width, bidirectional, line or
/// paragraph separator character, and at least one visible character.
///
/// # Errors
///
/// The text breaks the rule.
pub fn check_label(text: &str, max_bytes: usize) -> Result<(), ObjectError> {
    label_reason(text, max_bytes).map_err(|reason| invalid("label", reason))
}

/// [`check_label`] naming `field`; an empty text is allowed when `allow_empty`.
fn label(
    field: &'static str,
    text: &str,
    max: usize,
    allow_empty: bool,
) -> Result<(), ObjectError> {
    if allow_empty && text.is_empty() {
        return Ok(());
    }
    label_reason(text, max).map_err(|reason| invalid(field, reason))
}

/// Whether chat `text` is plain: its newline and tab are kept, every other control and the
/// bidirectional characters are not. The wire rule, for a writer to apply before it signs.
#[must_use]
pub fn is_plain_chat(text: &str) -> bool {
    !text
        .chars()
        .any(|c| (c.is_control() && c != '\n' && c != '\t') || bidirectional(c))
}

/// Chat text keeps its newline and tab; every other control and the bidirectional characters
/// are refused.
fn check_chat_text(text: &str) -> Result<(), ObjectError> {
    if text.is_empty() || text.len() > MAX_CHAT_TEXT_WIRE_BYTES {
        return Err(invalid("text", "empty or above the wire bound"));
    }
    if !is_plain_chat(text) {
        return Err(invalid("text", "a control or bidirectional character"));
    }
    Ok(())
}

/// Parse a body into its type and require that the type writes it back unchanged: no unknown
/// field (the types deny them), no missing optional field, one encoding.
fn parse_body<'a, T>(body: &'a Value, what: &'static str) -> Result<T, ObjectError>
where
    T: Deserialize<'a> + Serialize,
{
    let parsed = T::deserialize(body).map_err(|_| invalid("body", what))?;
    let written = serde_json::to_value(&parsed).map_err(|_| ObjectError::Malformed)?;
    if written != *body {
        return Err(ObjectError::Noncanonical);
    }
    Ok(parsed)
}

/// The terms of a room: what an invite shows and an acceptance binds (AD-2804). The name never
/// changes; the creator changes the topic and the budget with a `terms` entry (SW-30).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terms {
    pub name: String,
    pub topic: String,
    pub budget: Budget,
}

impl Terms {
    /// SHA-256 over the domain, then each field length-prefixed or tagged, so two different
    /// terms never share a preimage.
    #[must_use]
    pub fn digest(&self) -> Hash32 {
        let mut hasher = Sha256::new();
        hasher.update(TERMS_DOMAIN);
        hasher.update([0x01]);
        for text in [&self.name, &self.topic] {
            hasher.update((text.len() as u64).to_be_bytes());
            hasher.update(text.as_bytes());
        }
        for dimension in [self.budget.tokens, self.budget.cost_micros] {
            match dimension {
                Some(value) => {
                    hasher.update([1]);
                    hasher.update(value.to_be_bytes());
                }
                None => hasher.update([0]),
            }
        }
        Hash32(hasher.finalize().into())
    }
}

/// The body of the genesis entry: the room's terms and its creator's descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisBody {
    pub name: String,
    pub topic: String,
    pub budget: Budget,
    pub creator: MemberDescriptor,
}

impl GenesisBody {
    /// Parse and judge a genesis body for a room of `version`.
    ///
    /// # Errors
    ///
    /// The body is not exactly a genesis body, or breaks a bound.
    pub fn from_value(body: &Value, version: u16) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a genesis body")?;
        label("name", &parsed.name, MAX_NAME_BYTES, false)?;
        label("topic", &parsed.topic, MAX_TOPIC_BYTES, true)?;
        parsed.budget.check("budget")?;
        parsed.creator.check("creator", version)?;
        Ok(parsed)
    }

    /// The terms this genesis opens the room with.
    #[must_use]
    pub fn terms(&self) -> Terms {
        Terms {
            name: self.name.clone(),
            topic: self.topic.clone(),
            budget: self.budget,
        }
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a v1 `invite`: the invitee exactly as the inviter's pairing holds it, the digest
/// of the terms the invite shows, and the inviter's issue time (display only; the inviter's
/// host judges expiry on its own monotonic clock, AD-2804).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteBody {
    pub invitee: PeerId,
    pub invitee_key: String,
    pub invitee_relay: Option<String>,
    pub terms_digest: Hash32,
    pub issued_ms: u64,
}

impl InviteBody {
    /// # Errors
    ///
    /// The body is not exactly an invite body, the key does not belong to the invitee, or the
    /// relay is not one short line.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not an invite body")?;
        let key: [u8; 32] = decode_fixed(&parsed.invitee_key)
            .map_err(|_| invalid("invitee_key", "not an Ed25519 key in base64url"))?;
        if URL_SAFE_NO_PAD.encode(key) != parsed.invitee_key {
            return Err(ObjectError::Noncanonical);
        }
        if !parsed.invitee.matches_public_key(&key) {
            return Err(invalid("invitee_key", "does not belong to the invitee"));
        }
        if let Some(relay) = &parsed.invitee_relay {
            label("invitee_relay", relay, MAX_RELAY_BYTES, false)?;
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The invitee's consent, bound to one invite and to the terms digest it saw (AD-2804,
/// AD-2811). It is signed under its own domain, so it can be wrapped unchanged in a `join`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedAcceptance {
    pub invite: EntryHash,
    pub terms_digest: Hash32,
    pub joiner: PeerId,
    pub key: String,
    pub descriptor: MemberDescriptor,
    pub sig: String,
}

/// What the invitee decides; the signer adds its identity and the signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsignedAcceptance {
    pub invite: EntryHash,
    pub terms_digest: Hash32,
    pub descriptor: MemberDescriptor,
}

impl SignedAcceptance {
    /// The bytes the signature covers: the canonical JSON of the statement with `sig: null`.
    fn unsigned_bytes(&self) -> Result<Vec<u8>, ObjectError> {
        let mut value = serde_json::to_value(self).map_err(|_| ObjectError::Malformed)?;
        if let Some(fields) = value.as_object_mut() {
            fields.insert("sig".to_owned(), Value::Null);
        }
        serde_json::to_vec(&value).map_err(|_| ObjectError::Malformed)
    }

    /// Check the key against the joiner, the descriptor against the room's `version` and the
    /// signature against the key.
    ///
    /// # Errors
    ///
    /// Any of them fails.
    pub fn verify(&self, version: u16) -> Result<(), ObjectError> {
        let key: [u8; 32] = decode_fixed(&self.key)?;
        if URL_SAFE_NO_PAD.encode(key) != self.key {
            return Err(ObjectError::Noncanonical);
        }
        if !self.joiner.matches_public_key(&key) {
            return Err(ObjectError::KeyNotAuthor);
        }
        self.descriptor.check("descriptor", version)?;
        let signature: [u8; 64] = decode_fixed(&self.sig)?;
        VerifyingKey::from_bytes(&key)
            .map_err(|_| ObjectError::BadSignature)?
            .verify_strict(
                &preimage(ACCEPT_DOMAIN, &self.unsigned_bytes()?),
                &Signature::from_bytes(&signature),
            )
            .map_err(|_| ObjectError::BadSignature)
    }
}

/// Sign an acceptance with `signer`, who becomes the joiner. The descriptor is judged against
/// the room's `version` first, so an out-of-profile statement is never signed.
///
/// # Errors
///
/// The descriptor breaks a bound, or the statement cannot be encoded.
pub fn sign_acceptance(
    signer: &AgentSigner,
    version: u16,
    unsigned: UnsignedAcceptance,
) -> Result<SignedAcceptance, ObjectError> {
    let identity = signer.identity();
    let mut statement = SignedAcceptance {
        invite: unsigned.invite,
        terms_digest: unsigned.terms_digest,
        joiner: identity.peer_id.clone(),
        key: URL_SAFE_NO_PAD.encode(&identity.public_key),
        descriptor: unsigned.descriptor,
        sig: String::new(),
    };
    statement.descriptor.check("descriptor", version)?;
    let signature = signer.sign_detached(&preimage(ACCEPT_DOMAIN, &statement.unsigned_bytes()?));
    statement.sig = URL_SAFE_NO_PAD.encode(signature.as_bytes());
    Ok(statement)
}

/// The body of a v1 `join`: the acceptance statement, wrapped unchanged. The inviter's host
/// appends it after its own checks (AD-2804); the fold judges it again from the record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinBody {
    pub acceptance: SignedAcceptance,
}

impl JoinBody {
    /// # Errors
    ///
    /// The body is not exactly a wrapped acceptance, or the acceptance does not verify.
    pub fn from_value(body: &Value, version: u16) -> Result<Self, ObjectError> {
        let parsed = Self::from_verified(body)?;
        parsed.acceptance.verify(version)?;
        Ok(parsed)
    }

    /// Read the shape of a body that [`Self::from_value`] already accepted, without checking
    /// the signature again: for an entry that came through `verify_entry`.
    ///
    /// # Errors
    ///
    /// The body is not exactly a wrapped acceptance.
    pub fn from_verified(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a join body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// A v1 `leave` has no fields: the author leaves its own membership.
///
/// # Errors
///
/// The body is anything but an empty object.
pub fn check_leave_body(body: &Value) -> Result<(), ObjectError> {
    if body.as_object().is_some_and(serde_json::Map::is_empty) {
        Ok(())
    } else {
        Err(invalid("body", "a leave has no fields"))
    }
}

/// The body of a v1 `remove`: the member whose membership ends. Creator only (SW-30); one that
/// names the creator is invalid (AD-2802).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveBody {
    pub target: PeerId,
}

impl RemoveBody {
    /// # Errors
    ///
    /// The body is not exactly `{target}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a remove body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a v1 `terms`: the topic and budget in force from this entry on. Creator only
/// (SW-30). The name never changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TermsBody {
    pub topic: String,
    pub budget: Budget,
}

impl TermsBody {
    /// # Errors
    ///
    /// The body is not exactly `{topic, budget}` or breaks a bound of the genesis terms.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a terms body")?;
        label("topic", &parsed.topic, MAX_TOPIC_BYTES, true)?;
        parsed.budget.check("budget")?;
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a v1 `refused`: the entry the author's host refused and why. Record-layer
/// evidence only (AD-2805); it is never an input to the authority fold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefusedBody {
    pub target: EntryHash,
    pub reason: RefusalReason,
}

impl RefusedBody {
    /// # Errors
    ///
    /// The body is not exactly `{target, reason}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a refused body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of `coop_appoint` and `coop_withdraw` (profile 3): the member whose co-operator
/// role the creator grants or takes back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoopBody {
    pub member: PeerId,
}

impl CoopBody {
    /// # Errors
    ///
    /// The body is not exactly `{member}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a co-operator body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of `succession` (profile 3): the current member who becomes the creator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuccessionBody {
    pub successor: PeerId,
}

impl SuccessionBody {
    /// # Errors
    ///
    /// The body is not exactly `{successor}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a succession body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of `archive` (profile 3): exactly `{}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveBody {}

impl ArchiveBody {
    /// # Errors
    ///
    /// The body is not exactly `{}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "an archive has no fields")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a v1 `chat`: text only. No addressing, no model delivery, no wake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatBody {
    pub text: String,
}

impl ChatBody {
    /// # Errors
    ///
    /// The body is not exactly `{text}`, or the text is empty or above the wire bound.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a chat body")?;
        check_chat_text(&parsed.text)?;
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `chat` in a profile with addressing: the text, who it names, and the entry it
/// answers. Always all three fields, so one message has one encoding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatBodyV2 {
    pub text: String,
    /// The members whose agents the message names: ascending, no duplicate, at most
    /// [`MAX_NAMES`].
    pub names: Vec<PeerId>,
    pub reply_to: Option<EntryHash>,
}

impl ChatBodyV2 {
    /// # Errors
    ///
    /// The body is not exactly `{text, names, reply_to}`, the text is empty or above the wire
    /// bound, or `names` is not a short, strictly ascending list.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a chat body")?;
        check_chat_text(&parsed.text)?;
        if parsed.names.len() > MAX_NAMES || !parsed.names.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err(invalid("names", "not a short strictly ascending list"));
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `mediator`: the member whose agent is the room's mediator from here on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediatorBody {
    pub member: PeerId,
}

impl MediatorBody {
    /// # Errors
    ///
    /// The body is not exactly `{member}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a mediator body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `summary`: a one-line account of a discussion and the messages it covers. It
/// decides nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummaryBody {
    pub text: String,
    /// Ascending, no duplicate, at most [`MAX_COVERS`].
    pub covers: Vec<EntryHash>,
}

impl SummaryBody {
    /// # Errors
    ///
    /// The body is not exactly `{text, covers}`, the text breaks the label rule or
    /// [`MAX_SUMMARY_BYTES`], or `covers` is not a short, strictly ascending list.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a summary body")?;
        label("text", &parsed.text, MAX_SUMMARY_BYTES, false)?;
        if parsed.covers.len() > MAX_COVERS
            || !parsed.covers.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err(invalid("covers", "not a short strictly ascending list"));
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `close_proposal`: the mediator proposes that a discussion be closed. It closes
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseProposalBody {
    pub discussion: EntryHash,
    pub note: Option<String>,
}

impl CloseProposalBody {
    /// # Errors
    ///
    /// The body is not exactly `{discussion, note}`, or the note breaks the label rule or
    /// [`MAX_NOTE_BYTES`].
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a close proposal body")?;
        if let Some(note) = &parsed.note {
            label("note", note, MAX_NOTE_BYTES, false)?;
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// What became of a naming on the woken host: the closed set of a `wake` entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeClass {
    Queued,
    Held,
    Admitted,
    Refused,
    Unknown,
}

/// The body of a `wake`: evidence the woken host writes about one naming.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeBody {
    pub naming: EntryHash,
    pub class: WakeClass,
    pub reason: Option<String>,
}

impl WakeBody {
    /// # Errors
    ///
    /// The body is not exactly `{naming, class, reason}`, or the reason breaks the label rule
    /// or [`MAX_REASON_BYTES`].
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a wake body")?;
        if let Some(reason) = &parsed.reason {
            label("reason", reason, MAX_REASON_BYTES, false)?;
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `chat` in a profile with items: a version 2 chat that may belong to one item's
/// discussion. Always all four fields, so one message has one encoding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatBodyV5 {
    pub text: String,
    /// The members whose agents the message names: ascending, no duplicate, at most
    /// [`MAX_NAMES`].
    pub names: Vec<PeerId>,
    pub reply_to: Option<EntryHash>,
    /// The item whose discussion the message belongs to; `None` for the room's.
    pub item: Option<EntryHash>,
}

impl ChatBodyV5 {
    /// # Errors
    ///
    /// The body is not exactly `{text, names, reply_to, item}`, the text is empty or above the
    /// wire bound, or `names` is not a short, strictly ascending list.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a chat body")?;
        check_chat_text(&parsed.text)?;
        if parsed.names.len() > MAX_NAMES || !parsed.names.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err(invalid("names", "not a short strictly ascending list"));
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

impl From<ChatBodyV2> for ChatBodyV5 {
    /// A room chat: the discussion of no item.
    fn from(chat: ChatBodyV2) -> Self {
        Self {
            text: chat.text,
            names: chat.names,
            reply_to: chat.reply_to,
            item: None,
        }
    }
}

/// The body of a `mediator` in a profile with items: the member whose agent mediates the room
/// (`item` absent) or one item's discussion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediatorBodyV5 {
    pub member: PeerId,
    pub item: Option<EntryHash>,
}

impl MediatorBodyV5 {
    /// # Errors
    ///
    /// The body is not exactly `{member, item}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a mediator body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of an `item`: a piece of work of one domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemBody {
    pub domain: String,
    pub title: String,
}

impl ItemBody {
    /// # Errors
    ///
    /// The body is not exactly `{domain, title}`, or either breaks the label rule or its bound
    /// ([`MAX_DOMAIN_BYTES`], [`MAX_ITEM_TITLE_BYTES`]).
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not an item body")?;
        label("domain", &parsed.domain, MAX_DOMAIN_BYTES, false)?;
        label("title", &parsed.title, MAX_ITEM_TITLE_BYTES, false)?;
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `take`: the author's agent claims `item`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakeBody {
    pub item: EntryHash,
}

impl TakeBody {
    /// # Errors
    ///
    /// The body is not exactly `{item}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a take body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `release`: the holder's operator gives `item` back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBody {
    pub item: EntryHash,
}

impl ReleaseBody {
    /// # Errors
    ///
    /// The body is not exactly `{item}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a release body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// The body of a `contribution`: the marker of a product the author's host holds. The body of
/// the product never enters the record; the marker names it by its hash and is never edited.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionBody {
    pub item: EntryHash,
    pub content_hash: Hash32,
    pub size: u64,
    pub summary: String,
    pub product: Product,
    /// Repository-relative paths the product touches: normalised, ascending, no duplicate.
    pub touches: Vec<String>,
    /// The workspace's root commit, or empty when it has none.
    pub repo: String,
    pub supersedes: Option<EntryHash>,
    /// Ascending, no duplicate, at most [`MAX_RESOLVES`]. A profile says whether it may be used.
    pub resolves: Vec<EntryHash>,
}

impl ContributionBody {
    /// # Errors
    ///
    /// The body is not exactly its nine fields, the size is above [`MAX_PRODUCT_BYTES`], the
    /// summary breaks the label rule or [`MAX_SUMMARY_BYTES`], a path is not plain and
    /// repository-relative, `touches` is not a short strictly ascending list, `repo` is neither
    /// empty nor a hexadecimal commit hash, or `resolves` is not a short strictly ascending list.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse_body(body, "not a contribution body")?;
        if parsed.size > MAX_PRODUCT_BYTES {
            return Err(invalid("size", "above the product bound"));
        }
        label("summary", &parsed.summary, MAX_SUMMARY_BYTES, false)?;
        if parsed.touches.len() > MAX_TOUCHED_PATHS
            || !parsed.touches.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err(invalid("touches", "not a short strictly ascending list"));
        }
        if !parsed.touches.iter().all(|path| plain_path(path)) {
            return Err(invalid(
                "touches",
                "a path is not plain and repository-relative",
            ));
        }
        let commit = matches!(parsed.repo.len(), 40 | 64)
            && parsed
                .repo
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !(parsed.repo.is_empty() || commit) {
            return Err(invalid("repo", "neither empty nor a commit hash"));
        }
        if parsed.resolves.len() > MAX_RESOLVES
            || !parsed.resolves.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err(invalid("resolves", "not a short strictly ascending list"));
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// A repository-relative path as a patch names it: not empty, within [`MAX_PATH_BYTES`], no
/// control or hidden character, no leading or trailing slash, and no empty, `.` or `..`
/// component.
fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && !path.starts_with('/')
        && !path
            .chars()
            .any(|c| c.is_control() || hidden(c) || c == '\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The body of a `discussion_close`: the opener's operator answers a close proposal, or closes
/// an item's discussion unasked. `kept` is the answer "keep it open" and changes nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscussionCloseBody {
    pub item: EntryHash,
    pub proposal: Option<EntryHash>,
    pub kept: bool,
}

impl DiscussionCloseBody {
    /// # Errors
    ///
    /// The body is not exactly `{item, proposal, kept}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse_body(body, "not a discussion close body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        serde_json::to_value(self).map_err(|_| ObjectError::Malformed)
    }
}

/// Who acted: the author host's attestation, never proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    Agent,
    Operator,
}

/// A room entry before signing; the signer adds the author's key and the signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsignedEntry {
    pub v: u16,
    pub room: Option<RoomId>,
    pub author: PeerId,
    pub membership: Option<Hash32>,
    pub seq: u64,
    pub prev: Option<EntryHash>,
    pub deps: Vec<EntryHash>,
    pub actor: Actor,
    pub at_ms: u64,
    pub kind: Kind,
    pub body: Value,
}

/// A signed entry: canonical bytes without the line feed, and their hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedEntry {
    bytes: Vec<u8>,
    hash: EntryHash,
}

impl SignedEntry {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn hash(&self) -> EntryHash {
        self.hash
    }
}

/// An entry whose encoding, profile rules, key and signature were all checked. Only
/// [`verify_entry`] makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedEntry {
    signed: SignedEntry,
    entry: UnsignedEntry,
    public_key: [u8; 32],
}

impl VerifiedEntry {
    #[must_use]
    pub fn entry(&self) -> &UnsignedEntry {
        &self.entry
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.signed.as_bytes()
    }

    #[must_use]
    pub fn hash(&self) -> EntryHash {
        self.signed.hash
    }

    #[must_use]
    pub fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    /// The room this entry belongs to; for the genesis, the hash of its own signed bytes.
    #[must_use]
    pub fn room_id(&self) -> RoomId {
        self.entry
            .room
            .unwrap_or_else(|| RoomId::from_hash(*self.signed.hash.as_hash()))
    }

    /// The feed this entry extends.
    #[must_use]
    pub fn feed_key(&self) -> FeedKey {
        FeedKey {
            author: self.entry.author.clone(),
            membership: self
                .entry
                .membership
                .unwrap_or_else(|| *self.room_id().as_hash()),
        }
    }
}

/// The wire form of an entry. Field order does not matter: canonical bytes sort the keys.
#[derive(Serialize, Deserialize)]
struct Wire {
    v: u16,
    room: Option<RoomId>,
    author: PeerId,
    key: String,
    membership: Option<Hash32>,
    seq: u64,
    prev: Option<EntryHash>,
    deps: Vec<EntryHash>,
    actor: Actor,
    at_ms: u64,
    kind: String,
    body: Value,
    sig: Option<String>,
}

const FIELDS: [&str; 13] = [
    "actor",
    "at_ms",
    "author",
    "body",
    "deps",
    "key",
    "kind",
    "membership",
    "prev",
    "room",
    "seq",
    "sig",
    "v",
];

/// The canonical compact sorted-key JSON of `value`.
pub(super) fn canonical<T: Serialize>(value: &T) -> Result<Vec<u8>, ObjectError> {
    let value = serde_json::to_value(value).map_err(|_| ObjectError::Malformed)?;
    serde_json::to_vec(&value).map_err(|_| ObjectError::Malformed)
}

/// What a signature covers: `domain ‖ 0x01 ‖ u64be(len(S)) ‖ S` (AD-2811).
pub(super) fn preimage(domain: &[u8], unsigned: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(domain.len() + 9 + unsigned.len());
    out.extend_from_slice(domain);
    out.push(0x01);
    out.extend_from_slice(&(unsigned.len() as u64).to_be_bytes());
    out.extend_from_slice(unsigned);
    out
}

pub(super) fn decode_fixed<const N: usize>(text: &str) -> Result<[u8; N], ObjectError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| ObjectError::Malformed)?;
    bytes.try_into().map_err(|_| ObjectError::Malformed)
}

/// Sign `entry` with `signer`, who must be its author. The entry is judged against its
/// profile first, so a rule-breaking entry is never signed.
///
/// # Errors
///
/// The signer is not the author, the entry is outside its profile, or it is above the size bound.
pub fn sign_entry(signer: &AgentSigner, entry: UnsignedEntry) -> Result<SignedEntry, ObjectError> {
    let identity = signer.identity();
    if identity.peer_id != entry.author {
        return Err(ObjectError::SignerNotAuthor);
    }
    Profile::for_genesis(entry.v)?.check(&entry)?;
    let mut wire = Wire {
        v: entry.v,
        room: entry.room,
        author: entry.author,
        key: URL_SAFE_NO_PAD.encode(&identity.public_key),
        membership: entry.membership,
        seq: entry.seq,
        prev: entry.prev,
        deps: entry.deps,
        actor: entry.actor,
        at_ms: entry.at_ms,
        kind: entry.kind.as_str().to_owned(),
        body: entry.body,
        sig: None,
    };
    let signature = signer.sign_detached(&preimage(ENTRY_DOMAIN, &canonical(&wire)?));
    wire.sig = Some(URL_SAFE_NO_PAD.encode(signature.as_bytes()));
    let bytes = canonical(&wire)?;
    if bytes.len() > MAX_ENTRY_BYTES {
        return Err(ObjectError::TooLarge {
            size: bytes.len(),
            limit: MAX_ENTRY_BYTES,
        });
    }
    let hash = EntryHash::from_hash(Hash32::of(&bytes));
    Ok(SignedEntry { bytes, hash })
}

/// Verify received entry bytes (without the line feed): size, canonical encoding, profile
/// rules, that the key derives the author, and the signature.
///
/// # Errors
///
/// Any of the above fails. The size is judged before anything is parsed.
pub fn verify_entry(bytes: &[u8]) -> Result<VerifiedEntry, ObjectError> {
    if bytes.len() > MAX_ENTRY_BYTES {
        return Err(ObjectError::TooLarge {
            size: bytes.len(),
            limit: MAX_ENTRY_BYTES,
        });
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ObjectError::Malformed)?;
    let Value::Object(fields) = &value else {
        return Err(ObjectError::Malformed);
    };
    if fields.keys().any(|name| !FIELDS.contains(&name.as_str())) {
        return Err(ObjectError::UnknownField);
    }
    if FIELDS.iter().any(|name| !fields.contains_key(*name)) {
        return Err(ObjectError::MissingField);
    }
    let mut wire: Wire = serde_json::from_value(value).map_err(|_| ObjectError::Malformed)?;
    if canonical(&wire)? != bytes {
        return Err(ObjectError::Noncanonical);
    }
    let profile = Profile::for_genesis(wire.v)?;
    let kind = profile.kind(&wire.kind).ok_or(ObjectError::UnknownKind)?;
    let signature_text = wire.sig.take().ok_or(ObjectError::Unsigned)?;
    let unsigned_bytes = canonical(&wire)?;
    let public_key: [u8; 32] = decode_fixed(&wire.key)?;
    if !wire.author.matches_public_key(&public_key) {
        return Err(ObjectError::KeyNotAuthor);
    }
    let entry = UnsignedEntry {
        v: wire.v,
        room: wire.room,
        author: wire.author,
        membership: wire.membership,
        seq: wire.seq,
        prev: wire.prev,
        deps: wire.deps,
        actor: wire.actor,
        at_ms: wire.at_ms,
        kind,
        body: wire.body,
    };
    profile.check(&entry)?;
    let signature: [u8; 64] = decode_fixed(&signature_text)?;
    VerifyingKey::from_bytes(&public_key)
        .map_err(|_| ObjectError::BadSignature)?
        .verify_strict(
            &preimage(ENTRY_DOMAIN, &unsigned_bytes),
            &Signature::from_bytes(&signature),
        )
        .map_err(|_| ObjectError::BadSignature)?;
    let hash = EntryHash::from_hash(Hash32::of(bytes));
    Ok(VerifiedEntry {
        signed: SignedEntry {
            bytes: bytes.to_vec(),
            hash,
        },
        entry,
        public_key,
    })
}
