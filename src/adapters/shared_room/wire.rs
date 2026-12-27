//! Room link frames (AD-2803, AD-2811): the closed set of operations one host sends another
//! over the peer link, and the strict decoder that stands between those bytes and the room.
//!
//! A link frame is an ordinary signed `AgentEnvelope` of kind [`MessageKind::Room`]. Its body is
//! one JSON **string** holding the compact frame text. The envelope signature covers a
//! re-serialization of the body, so a duplicated field inside a body object would collapse before
//! any room code could see it; as a string the text reaches [`decode_link`] exactly as signed and
//! a duplicate is refused where it is read. The text is
//!
//! ```text
//! {"op":{"<operation>":{..}},"room":"<room id>","to":"<destination peer>","v":<room version>}
//! ```
//!
//! - `to` is the receiving `PeerId`, inside the signature. The envelope's own `recipient` is
//!   checked in the sender's namespace, so it names no destination (AD-2811).
//! - `op` holds exactly one operation of the closed set in [`RoomOp`].
//! - `v` is the room protocol version the frame concerns. An unsupported one is refused as
//!   [`LinkError::UnsupportedVersion`] before anything else is read, so a newer build's frame
//!   is told apart from a malformed one (AD-2814).
//!
//! Signed objects (entries, acceptance and head statements) travel as base64url strings of their
//! exact bytes, wrapped in [`ObjectBytes`]. Decoding never parses or re-serializes them: the
//! store verifies them later, on the bytes it received. Every list, page and declared length is
//! judged against its bound before anything is allocated for it, and no error text carries
//! received content.
//!
//! The reply to one frame is a short token ([`RoomReply`]) that rides the transport's frame
//! answer; history and statements come back as frames of their own.

use std::cell::Cell;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand_core::{OsRng, RngCore};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use thiserror::Error;

use super::object::{Budget, EntryHash, FeedKey, Hash32, MAX_LABEL_BYTES, RoomId, check_label};
use super::product::{MAX_CHUNK_BYTES, MAX_PRODUCT_BYTES};
use super::profile::{
    Kind, MAX_DEPS, MAX_ENTRY_BYTES, MAX_FEED_ENTRIES, MAX_NAME_BYTES, MAX_TOPIC_BYTES, Profile,
};
use crate::adapters::rap::{AgentSigner, VerifyError};
use crate::domain::models::{
    AgentEnvelope, AgentId, CorrelationId, FeedPosition, MAX_FRAME_ANSWER_BYTES, MessageKind,
    PeerId,
};

#[path = "wire_approval.rs"]
mod approval;
pub use approval::{
    ApprovalDetail, DetailReply, Fallback, FallbackRefusal, MAX_DETAIL_TEXT_BYTES, WireChoice,
};

/// Objects in one page of entries, pushed or pulled, and in an invite's closure.
pub const MAX_PAGE_OBJECTS: usize = 64;
/// Bytes of all objects in one page, or in one invite frame.
pub const MAX_PAGE_BYTES: usize = 512 * 1024;
/// One acceptance or head statement.
pub const MAX_STATEMENT_BYTES: usize = 64 * 1024;
/// Heads one pull names: feeds, with the lowest sequence wanted of each.
pub const MAX_PULL_FEEDS: usize = 64;
/// Hashes of one feed's locator: entries the asker holds, newest first.
pub const MAX_LOCATOR: usize = 16;
/// Entry hashes one pull names directly: one entry's `prev` and its `deps`.
pub const MAX_PULL_HASHES: usize = MAX_DEPS + 1;
/// Terms a void frame can name.
const MAX_CHANGED_TERMS: usize = 4;
/// Lines in an invite's roster snapshot: the member cap of a room.
pub const MAX_ROSTER: usize = 16;
/// The frame text, before anything in it is read.
pub const MAX_LINK_BODY_BYTES: usize = 1024 * 1024;
/// The frame text of a `body` frame: one chunk as base64url and the few bytes around it. A
/// chunk is the largest thing a frame carries, so it has a bound of its own; every other
/// operation keeps [`MAX_LINK_BODY_BYTES`].
pub const MAX_BODY_FRAME_BYTES: usize = encoded_len(MAX_CHUNK_BYTES) + 4 * 1024;
/// Chunks of one body: the product bound over the chunk bound, and one more for the last, short
/// chunk of a body that is not a whole number of chunks.
pub const MAX_BODY_CHUNKS: u32 = (MAX_PRODUCT_BYTES / MAX_CHUNK_BYTES as u64) as u32 + 1;
/// How every `body` frame text begins: the keys of a frame are sorted and `op` is the first. A
/// frame text that does not begin so is bound by [`MAX_LINK_BODY_BYTES`] whatever it holds.
const BODY_FRAME_PREFIX: &str = "{\"op\":{\"body\":";
/// Life of a link frame, in wall milliseconds.
pub const LINK_FRAME_TTL_MS: i64 = 60_000;
/// Last segment of the sender id of every link frame, rooted at the sender's own `PeerId`.
pub const LINK_SENDER_SUFFIX: &str = "room-link";
/// Last segment of the recipient id of every link frame, rooted at the sender's own `PeerId`.
pub const LINK_RECIPIENT_SUFFIX: &str = "room-link-peer";

/// Fields one frame object may hold before it is refused unread.
const MAX_FIELDS: usize = 16;
/// Worst-case bytes of one text byte inside a JSON string (`\u00XX`).
const JSON_ESCAPE_FACTOR: usize = 6;

/// Why a frame was refused. No variant carries received content.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LinkError {
    #[error("the envelope is not a room frame")]
    NotRoomFrame,
    #[error("the frame text is above its bound")]
    Oversized,
    #[error("the frame is not well-formed")]
    Malformed,
    #[error("the frame has a field this version does not define")]
    UnknownField,
    #[error("the frame lacks a field")]
    MissingField,
    #[error("the frame repeats a field")]
    DuplicateField,
    #[error("the frame names no operation")]
    NoOperation,
    #[error("the frame names more than one operation")]
    TwoOperations,
    #[error("the frame names an operation outside the closed set")]
    UnknownOperation,
    #[error("the frame is addressed to another host")]
    WrongDestination,
    #[error("the frame concerns a room protocol version this host does not implement")]
    UnsupportedVersion,
    #[error("a list in the frame is above its bound")]
    ListTooLong,
    #[error("an object in the frame is above its bound")]
    ObjectTooLarge,
    #[error("the objects of the frame together are above their bound")]
    PageTooLarge,
    #[error("the invite's genesis does not belong to its room")]
    RoomMismatch,
}

impl LinkError {
    /// The class a receiver sends back for this refusal.
    #[must_use]
    pub fn refusal(&self) -> LinkRefusal {
        match self {
            Self::WrongDestination => LinkRefusal::NotForThisHost,
            Self::UnsupportedVersion => LinkRefusal::UnsupportedVersion,
            Self::Oversized | Self::ListTooLong | Self::ObjectTooLarge | Self::PageTooLarge => {
                LinkRefusal::TooLarge
            }
            Self::NotRoomFrame
            | Self::Malformed
            | Self::UnknownField
            | Self::MissingField
            | Self::DuplicateField
            | Self::NoOperation
            | Self::TwoOperations
            | Self::UnknownOperation
            | Self::RoomMismatch => LinkRefusal::Malformed,
        }
    }
}

/// Why a frame could not be built.
#[derive(Debug, Error)]
pub enum EncodeError {
    #[error(transparent)]
    Link(#[from] LinkError),
    #[error("the frame could not be signed: {0}")]
    Sign(#[from] VerifyError),
}

/// The class of refusal a receiver names. Classes, never prose: the sender words its own message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkRefusal {
    /// This host has rooms off.
    RoomsOff,
    /// This host holds no such room.
    UnknownRoom,
    /// The sender is not a current member of the room.
    NotMember,
    /// The sender is a member but may not do this.
    NotAuthorized,
    /// The frame's signed destination is not this host.
    NotForThisHost,
    /// The room's protocol version is not implemented here.
    UnsupportedVersion,
    /// The frame was not well-formed.
    Malformed,
    /// The frame was above a bound.
    TooLarge,
    /// A landing of this very proof is under way on the receiving host.
    Busy,
    /// The producer holds no body of that hash to give this member.
    UnknownBody,
    /// A class this build does not know. Decoded only, never sent.
    Unclassified,
}

impl LinkRefusal {
    const fn token(self) -> &'static str {
        match self {
            Self::RoomsOff => "rooms_off",
            Self::UnknownRoom => "unknown_room",
            Self::NotMember => "not_member",
            Self::NotAuthorized => "not_authorized",
            Self::NotForThisHost => "not_for_this_host",
            Self::UnsupportedVersion => "unsupported_version",
            Self::Malformed => "malformed",
            Self::TooLarge => "too_large",
            Self::Busy => "busy",
            Self::UnknownBody => "unknown_body",
            Self::Unclassified => "unclassified",
        }
    }

    fn from_token(token: &str) -> Self {
        [
            Self::RoomsOff,
            Self::UnknownRoom,
            Self::NotMember,
            Self::NotAuthorized,
            Self::NotForThisHost,
            Self::UnsupportedVersion,
            Self::Malformed,
            Self::TooLarge,
            Self::Busy,
            Self::UnknownBody,
        ]
        .into_iter()
        .find(|class| class.token() == token)
        .unwrap_or(Self::Unclassified)
    }
}

const ACCEPTED_TOKEN: &str = "accepted";
const REFUSED_PREFIX: &str = "refused:";

/// The answer to one link frame: it was taken, or refused with a class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomReply {
    Accepted,
    Refused(LinkRefusal),
}

impl RoomReply {
    /// The token that rides the transport's frame answer; always within its bound.
    #[must_use]
    pub fn to_answer(self) -> String {
        match self {
            Self::Accepted => ACCEPTED_TOKEN.to_owned(),
            Self::Refused(class) => format!("{REFUSED_PREFIX}{}", class.token()),
        }
    }

    /// Read a received answer. A class this build does not know is still a refusal.
    ///
    /// # Errors
    ///
    /// The answer is above its bound or is neither token form.
    pub fn from_answer(answer: &str) -> Result<Self, LinkError> {
        if answer.len() > MAX_FRAME_ANSWER_BYTES {
            return Err(LinkError::Oversized);
        }
        if answer == ACCEPTED_TOKEN {
            return Ok(Self::Accepted);
        }
        answer
            .strip_prefix(REFUSED_PREFIX)
            .map(|class| Self::Refused(LinkRefusal::from_token(class)))
            .ok_or(LinkError::Malformed)
    }
}

/// A frame whose envelope signature, signer binding, validity window and replay position the
/// caller has already verified. Only ingress makes one, after `verify_envelope_reserved`.
#[derive(Clone, Debug)]
pub struct VerifiedHop {
    signer: PeerId,
    envelope: AgentEnvelope<Value>,
}

impl VerifiedHop {
    /// Wrap an envelope whose verification has succeeded; the signer is the verified identity.
    /// Crate-private: only the ingress that verified the envelope (and its replay position)
    /// may vouch for one.
    #[must_use]
    pub(crate) fn new(envelope: AgentEnvelope<Value>) -> Self {
        Self {
            signer: envelope.signer.peer_id.clone(),
            envelope,
        }
    }

    /// The `PeerId` the envelope signature proves.
    #[must_use]
    pub fn signer(&self) -> &PeerId {
        &self.signer
    }

    #[must_use]
    pub fn envelope(&self) -> &AgentEnvelope<Value> {
        &self.envelope
    }
}

/// The exact bytes of one signed object (a room entry or a statement), as received or as
/// produced by the signer. Nothing here parses or rewrites them.
#[derive(Clone, PartialEq, Eq)]
pub struct ObjectBytes(Vec<u8>);

impl ObjectBytes {
    /// The bytes of one signed room entry, without the storage line feed.
    ///
    /// # Errors
    ///
    /// The bytes are empty or above [`MAX_ENTRY_BYTES`].
    pub fn entry(bytes: Vec<u8>) -> Result<Self, LinkError> {
        Self::within(bytes, MAX_ENTRY_BYTES)
    }

    /// The bytes of one acceptance or head statement.
    ///
    /// # Errors
    ///
    /// The bytes are empty or above [`MAX_STATEMENT_BYTES`].
    pub fn statement(bytes: Vec<u8>) -> Result<Self, LinkError> {
        Self::within(bytes, MAX_STATEMENT_BYTES)
    }

    fn within(bytes: Vec<u8>, max: usize) -> Result<Self, LinkError> {
        if bytes.is_empty() {
            return Err(LinkError::Malformed);
        }
        if bytes.len() > max {
            return Err(LinkError::ObjectTooLarge);
        }
        Ok(Self(bytes))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl fmt::Debug for ObjectBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectBytes({} bytes)", self.0.len())
    }
}

/// A room's terms as the invite displays them; the signed terms digest binds them (AD-2804).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terms {
    pub name: String,
    pub topic: String,
    pub budget: Budget,
}

/// One line of an invite's roster snapshot, for display only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterLine {
    pub peer: PeerId,
    pub operator_label: String,
    pub agent_name: String,
}

/// An invite: the room's genesis, the entries that prove the inviter's authority, the invite
/// entry, and what the invitee's operator sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub genesis: ObjectBytes,
    pub closure: Vec<ObjectBytes>,
    pub invite: ObjectBytes,
    pub terms: Terms,
    pub roster: Vec<RosterLine>,
}

/// Why an inviter voids an invite it sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoidReason {
    TermsChanged,
    Archived,
    /// No member remains. Only a room whose profile has an archive says it; a frame of another
    /// room version that carries it is malformed.
    Ended,
}

/// The invitee's reply to an invite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The acceptance statement, bound to one invite.
    Accept(ObjectBytes),
    Decline(DeclineReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclineReason {
    /// The operator declined.
    Declined,
    /// A money budget the invitee's model cannot be priced under (AD-2807).
    Unpriced,
}

/// Which terms of a room changed, for an invite the change voided: the card tells the invitee.
/// The name never changes in version 1 and is carried for the versions that may.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedTerms {
    pub name: bool,
    pub topic: bool,
    /// The budget's token dimension.
    pub tokens: bool,
    /// The budget's money dimension.
    pub money: bool,
}

impl ChangedTerms {
    /// Whether nothing is named.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !(self.name || self.topic || self.tokens || self.money)
    }

    fn names(self) -> Vec<&'static str> {
        [
            (self.name, "name"),
            (self.topic, "topic"),
            (self.tokens, "tokens"),
            (self.money, "money"),
        ]
        .into_iter()
        .filter_map(|(set, name)| set.then_some(name))
        .collect()
    }
}

/// The inviter's typed refusal of an answer (AD-2804).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinRefusal {
    Expired,
    TermsChanged,
    Archived,
    Ended,
    NotAuthority,
    RoomFull,
    /// The room has used every membership it can ever have (a lifetime cap, not a full roster).
    TooManyMemberships,
}

/// What the inviter settled for one invite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    /// The join entry and the entries that prove it.
    Joined {
        join: ObjectBytes,
        closure: Vec<ObjectBytes>,
    },
    Refused(JoinRefusal),
}

/// What is wanted of one feed: from `from_seq` on, or, when the asker holds a branch of the
/// feed that may not be the server's, from after the last entry both hold.
///
/// The `locator` names entries of this feed the asker holds: the head of each branch it knows,
/// and from each head the entries 1, 2, 4, 8, … below it down to the first of the feed (at
/// most [`MAX_LOCATOR`] in all). The server answers from after the highest `seq` of its own
/// chain that the locator names, so two branches of any length are bridged from their common
/// entry. A locator that names nothing the server holds, or none, means `from_seq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedWant {
    pub feed: FeedKey,
    pub from_seq: u64,
    pub locator: Vec<EntryHash>,
}

/// A request for history: feeds from a sequence, entries by hash, and the page the asker takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pull {
    pub feeds: Vec<FeedWant>,
    pub hashes: Vec<EntryHash>,
    pub max_objects: u16,
    pub max_bytes: u32,
}

/// The operations of room protocol version 1 (AD-2811): exactly one per link frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomOp {
    Invite(Box<Invite>),
    InviteVoid {
        invite: EntryHash,
        reason: VoidReason,
        /// Which terms changed; empty when the sender does not say.
        changed: ChangedTerms,
    },
    Answer {
        invite: EntryHash,
        answer: Answer,
    },
    JoinResult {
        invite: EntryHash,
        outcome: JoinOutcome,
    },
    /// The sender's signed head statement, unchanged.
    Heads {
        statement: ObjectBytes,
    },
    Pull(Pull),
    /// A page of history, unchanged, answering a pull.
    Entries {
        entries: Vec<ObjectBytes>,
        more: bool,
    },
    Push {
        entries: Vec<ObjectBytes>,
    },
    /// Ask the producer of a contribution for its body, by the hash the marker names. Only in
    /// rooms of a profile that has contributions. The reply is a token; the body comes back as
    /// `Body` frames, as history comes back as `Entries`.
    Fetch {
        hash: Hash32,
    },
    /// One chunk of a body, answering a `Fetch`: chunks 0, 1, 2, … in order, the last marked.
    /// At most [`MAX_CHUNK_BYTES`] of bytes; empty only for the last chunk.
    Body {
        hash: Hash32,
        seq: u32,
        last: bool,
        bytes: Vec<u8>,
    },
    /// Profile 7: the creator's host asks the waiting host for one wait's exact call, and the
    /// waiting host answers with the private text (Story 28.5).
    ApprovalDetail(ApprovalDetail),
    /// Profile 7: the creator's host answers one wait, and the waiting host says what it did.
    Fallback(Fallback),
}

/// One decoded or to-be-encoded link frame: the room, the destination the signature names, and
/// one operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomRequest {
    /// The room protocol version the frame concerns.
    pub version: u16,
    pub room: RoomId,
    /// The host this frame is for.
    pub to: PeerId,
    pub op: RoomOp,
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

/// The fields of one JSON object, each value still unread text. Built only by [`parse_fields`],
/// which refuses a duplicate key and an object of more than [`MAX_FIELDS`] fields.
struct Fields<'a> {
    items: Vec<(String, &'a RawValue)>,
}

impl<'a> Fields<'a> {
    fn take(&mut self, name: &str) -> Result<&'a RawValue, LinkError> {
        self.take_opt(name).ok_or(LinkError::MissingField)
    }

    fn take_opt(&mut self, name: &str) -> Option<&'a RawValue> {
        let at = self.items.iter().position(|(key, _)| key == name)?;
        Some(self.items.swap_remove(at).1)
    }

    /// Every field was taken: nothing here is a field this version does not define.
    fn finish(self) -> Result<(), LinkError> {
        if self.items.is_empty() {
            Ok(())
        } else {
            Err(LinkError::UnknownField)
        }
    }
}

struct FieldsSeed<'c> {
    duplicate: &'c Cell<bool>,
}

impl<'de> DeserializeSeed<'de> for FieldsSeed<'_> {
    type Value = Fields<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Fields<'de>, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for FieldsSeed<'_> {
    type Value = Fields<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields<'de>, A::Error> {
        let mut items: Vec<(String, &'de RawValue)> = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if items.len() >= MAX_FIELDS {
                return Err(de::Error::custom("too many fields"));
            }
            if items.iter().any(|(seen, _)| *seen == key) {
                self.duplicate.set(true);
                return Err(de::Error::custom("duplicate field"));
            }
            items.push((key, map.next_value::<&'de RawValue>()?));
        }
        Ok(Fields { items })
    }
}

fn parse_fields(text: &str) -> Result<Fields<'_>, LinkError> {
    let duplicate = Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let parsed = FieldsSeed {
        duplicate: &duplicate,
    }
    .deserialize(&mut deserializer)
    .and_then(|fields| deserializer.end().map(|()| fields));
    match parsed {
        Ok(fields) => Ok(fields),
        Err(_) if duplicate.get() => Err(LinkError::DuplicateField),
        Err(_) => Err(LinkError::Malformed),
    }
}

struct ListSeed<'c> {
    max: usize,
    over: &'c Cell<bool>,
}

impl<'de> DeserializeSeed<'de> for ListSeed<'_> {
    type Value = Vec<&'de RawValue>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for ListSeed<'_> {
    type Value = Vec<&'de RawValue>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<&'de RawValue>()? {
            if items.len() >= self.max {
                self.over.set(true);
                return Err(de::Error::custom("list above its bound"));
            }
            items.push(item);
        }
        Ok(items)
    }
}

/// The elements of a JSON list, each still unread, refusing the first element past `max`.
fn parse_list(raw: &RawValue, max: usize) -> Result<Vec<&RawValue>, LinkError> {
    let over = Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    let parsed = ListSeed { max, over: &over }
        .deserialize(&mut deserializer)
        .and_then(|items| deserializer.end().map(|()| items));
    match parsed {
        Ok(items) => Ok(items),
        Err(_) if over.get() => Err(LinkError::ListTooLong),
        Err(_) => Err(LinkError::Malformed),
    }
}

fn leaf<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Result<T, LinkError> {
    serde_json::from_str(raw.get()).map_err(|_| LinkError::Malformed)
}

fn text_field(raw: &RawValue, max: usize, allow_empty: bool) -> Result<String, LinkError> {
    if raw.get().len() > max.saturating_mul(JSON_ESCAPE_FACTOR) + 2 {
        return Err(LinkError::Malformed);
    }
    let text: String = leaf(raw)?;
    check_text(&text, max, allow_empty)?;
    Ok(text)
}

/// One line of plain text within `max` bytes: the rule the signed entries use (`check_label`),
/// so a frame cannot carry what an entry could not.
fn check_text(text: &str, max: usize, allow_empty: bool) -> Result<(), LinkError> {
    if text.is_empty() {
        return if allow_empty {
            Ok(())
        } else {
            Err(LinkError::Malformed)
        };
    }
    check_label(text, max).map_err(|_| LinkError::Malformed)
}

/// Bytes of a base64url string without padding that decodes to `n` bytes.
const fn encoded_len(n: usize) -> usize {
    (n * 4).div_ceil(3)
}

/// Bytes the objects of one frame may still use.
struct ByteBudget(usize);

impl ByteBudget {
    fn spend(&mut self, bytes: usize) -> Result<(), LinkError> {
        self.0 = self.0.checked_sub(bytes).ok_or(LinkError::PageTooLarge)?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum ObjectKind {
    Entry,
    Statement,
}

impl ObjectKind {
    const fn max(self) -> usize {
        match self {
            Self::Entry => MAX_ENTRY_BYTES,
            Self::Statement => MAX_STATEMENT_BYTES,
        }
    }
}

/// Decode one carried object. Its declared length is judged before the text is read, and its
/// bytes are the decoded bytes, nothing more.
fn object(
    raw: &RawValue,
    kind: ObjectKind,
    budget: &mut ByteBudget,
) -> Result<ObjectBytes, LinkError> {
    if raw.get().len() > encoded_len(kind.max()) + 2 {
        return Err(LinkError::ObjectTooLarge);
    }
    let text: &str = leaf(raw)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| LinkError::Malformed)?;
    budget.spend(bytes.len())?;
    ObjectBytes::within(bytes, kind.max())
}

fn objects(
    raw: &RawValue,
    max: usize,
    budget: &mut ByteBudget,
) -> Result<Vec<ObjectBytes>, LinkError> {
    parse_list(raw, max)?
        .into_iter()
        .map(|item| object(item, ObjectKind::Entry, budget))
        .collect()
}

fn entry_hash(raw: &RawValue) -> Result<EntryHash, LinkError> {
    leaf(raw)
}

fn token(raw: &RawValue) -> Result<&str, LinkError> {
    leaf(raw)
}

fn terms(raw: &RawValue) -> Result<Terms, LinkError> {
    let mut fields = parse_fields(raw.get())?;
    let parsed = Terms {
        name: text_field(fields.take("name")?, MAX_NAME_BYTES, false)?,
        topic: text_field(fields.take("topic")?, MAX_TOPIC_BYTES, true)?,
        budget: leaf(fields.take("budget")?)?,
    };
    fields.finish()?;
    Ok(parsed)
}

fn roster(raw: &RawValue) -> Result<Vec<RosterLine>, LinkError> {
    parse_list(raw, MAX_ROSTER)?
        .into_iter()
        .map(|item| {
            let mut fields = parse_fields(item.get())?;
            let line = RosterLine {
                peer: leaf(fields.take("peer")?)?,
                operator_label: text_field(fields.take("operator")?, MAX_LABEL_BYTES, false)?,
                agent_name: text_field(fields.take("agent")?, MAX_LABEL_BYTES, false)?,
            };
            fields.finish()?;
            Ok(line)
        })
        .collect()
}

fn feed_wants(raw: &RawValue) -> Result<Vec<FeedWant>, LinkError> {
    parse_list(raw, MAX_PULL_FEEDS)?
        .into_iter()
        .map(|item| {
            let mut fields = parse_fields(item.get())?;
            let want = FeedWant {
                feed: FeedKey {
                    author: leaf(fields.take("author")?)?,
                    membership: leaf::<Hash32>(fields.take("membership")?)?,
                },
                from_seq: leaf(fields.take("from")?)?,
                locator: parse_list(fields.take("locator")?, MAX_LOCATOR)?
                    .into_iter()
                    .map(entry_hash)
                    .collect::<Result<Vec<_>, _>>()?,
            };
            fields.finish()?;
            if want.from_seq >= MAX_FEED_ENTRIES {
                return Err(LinkError::Malformed);
            }
            Ok(want)
        })
        .collect()
}

fn decode_pull(mut args: Fields<'_>) -> Result<Pull, LinkError> {
    let max_objects: u64 = leaf(args.take("max_objects")?)?;
    let max_bytes: u64 = leaf(args.take("max_bytes")?)?;
    if max_objects > MAX_PAGE_OBJECTS as u64 || max_bytes > MAX_PAGE_BYTES as u64 {
        return Err(LinkError::PageTooLarge);
    }
    if max_objects == 0 || max_bytes == 0 {
        return Err(LinkError::Malformed);
    }
    let feeds = feed_wants(args.take("feeds")?)?;
    let hashes = parse_list(args.take("hashes")?, MAX_PULL_HASHES)?
        .into_iter()
        .map(entry_hash)
        .collect::<Result<Vec<_>, _>>()?;
    args.finish()?;
    if feeds.is_empty() && hashes.is_empty() {
        return Err(LinkError::Malformed);
    }
    Ok(Pull {
        feeds,
        hashes,
        max_objects: u16::try_from(max_objects).map_err(|_| LinkError::PageTooLarge)?,
        max_bytes: u32::try_from(max_bytes).map_err(|_| LinkError::PageTooLarge)?,
    })
}

fn decode_invite(mut args: Fields<'_>, room: &RoomId) -> Result<Invite, LinkError> {
    let mut budget = ByteBudget(MAX_PAGE_BYTES);
    let genesis = object(args.take("genesis")?, ObjectKind::Entry, &mut budget)?;
    if Hash32::of(genesis.as_bytes()) != *room.as_hash() {
        return Err(LinkError::RoomMismatch);
    }
    let invite = Invite {
        closure: objects(args.take("closure")?, MAX_PAGE_OBJECTS, &mut budget)?,
        invite: object(args.take("invite")?, ObjectKind::Entry, &mut budget)?,
        terms: terms(args.take("terms")?)?,
        roster: roster(args.take("roster")?)?,
        genesis,
    };
    args.finish()?;
    Ok(invite)
}

fn decode_answer(mut args: Fields<'_>) -> Result<RoomOp, LinkError> {
    let invite = entry_hash(args.take("invite")?)?;
    let answer = match (args.take_opt("accept"), args.take_opt("decline")) {
        (Some(statement), None) => Answer::Accept(object(
            statement,
            ObjectKind::Statement,
            &mut ByteBudget(MAX_STATEMENT_BYTES),
        )?),
        (None, Some(reason)) => Answer::Decline(match token(reason)? {
            "declined" => DeclineReason::Declined,
            "unpriced" => DeclineReason::Unpriced,
            _ => return Err(LinkError::Malformed),
        }),
        _ => return Err(LinkError::Malformed),
    };
    args.finish()?;
    Ok(RoomOp::Answer { invite, answer })
}

fn decode_join_result(mut args: Fields<'_>) -> Result<RoomOp, LinkError> {
    let invite = entry_hash(args.take("invite")?)?;
    let outcome = match (args.take_opt("join"), args.take_opt("refused")) {
        (Some(join), None) => {
            let mut budget = ByteBudget(MAX_PAGE_BYTES);
            let join = object(join, ObjectKind::Entry, &mut budget)?;
            let closure = objects(args.take("closure")?, MAX_PAGE_OBJECTS, &mut budget)?;
            JoinOutcome::Joined { join, closure }
        }
        (None, Some(reason)) => JoinOutcome::Refused(match token(reason)? {
            "expired" => JoinRefusal::Expired,
            "terms_changed" => JoinRefusal::TermsChanged,
            "archived" => JoinRefusal::Archived,
            "ended" => JoinRefusal::Ended,
            "not_authority" => JoinRefusal::NotAuthority,
            "room_full" => JoinRefusal::RoomFull,
            "too_many_memberships" => JoinRefusal::TooManyMemberships,
            _ => return Err(LinkError::Malformed),
        }),
        _ => return Err(LinkError::Malformed),
    };
    args.finish()?;
    Ok(RoomOp::JoinResult { invite, outcome })
}

/// Whether rooms of `version` have contributions, and so bodies to fetch.
pub(super) fn bodies_known(version: u16) -> bool {
    Profile::for_genesis(version).is_ok_and(|profile| profile.has(Kind::Contribution))
}

fn decode_fetch(mut args: Fields<'_>) -> Result<RoomOp, LinkError> {
    let hash: Hash32 = leaf(args.take("hash")?)?;
    args.finish()?;
    Ok(RoomOp::Fetch { hash })
}

fn decode_body(mut args: Fields<'_>) -> Result<RoomOp, LinkError> {
    let hash: Hash32 = leaf(args.take("hash")?)?;
    let seq: u32 = leaf(args.take("seq")?)?;
    let last: bool = leaf(args.take("last")?)?;
    let raw = args.take("bytes")?;
    args.finish()?;
    // The declared length is judged before the text is read, and the decoded length after.
    if raw.get().len() > encoded_len(MAX_CHUNK_BYTES) + 2 {
        return Err(LinkError::ObjectTooLarge);
    }
    let text: &str = leaf(raw)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| LinkError::Malformed)?;
    check_chunk(seq, last, &bytes)?;
    Ok(RoomOp::Body {
        hash,
        seq,
        last,
        bytes,
    })
}

/// The rule of one chunk, for the decoder and the encoder alike.
fn check_chunk(seq: u32, last: bool, bytes: &[u8]) -> Result<(), LinkError> {
    if bytes.len() > MAX_CHUNK_BYTES {
        return Err(LinkError::ObjectTooLarge);
    }
    if seq >= MAX_BODY_CHUNKS || (bytes.is_empty() && !last) {
        return Err(LinkError::Malformed);
    }
    Ok(())
}

/// Whether rooms of `version` can be archived and so ended: the profiles that may say
/// `ended` in an invite void.
fn knows_archive(version: u16) -> bool {
    Profile::for_genesis(version).is_ok_and(|profile| profile.has(Kind::Archive))
}

/// Whether rooms of `version` carry the approval fallback operations (profile 7 on).
pub(super) const fn approvals_known(version: u16) -> bool {
    version >= 7
}

fn decode_op(raw: &RawValue, room: &RoomId, version: u16) -> Result<RoomOp, LinkError> {
    let mut named = parse_fields(raw.get())?;
    let (name, args) = match named.items.len() {
        0 => return Err(LinkError::NoOperation),
        1 => named.items.remove(0),
        _ => return Err(LinkError::TwoOperations),
    };
    // The name is read before the arguments, so an unknown operation costs nothing more. The
    // two body operations are unknown to a room whose profile has no contributions.
    if !OPERATIONS.contains(&name.as_str())
        || (matches!(name.as_str(), "fetch" | "body") && !bodies_known(version))
        || (matches!(name.as_str(), "approval_detail" | "fallback") && !approvals_known(version))
    {
        return Err(LinkError::UnknownOperation);
    }
    let mut args = parse_fields(args.get())?;
    let op = match name.as_str() {
        "invite" => RoomOp::Invite(Box::new(decode_invite(args, room)?)),
        "invite_void" => {
            let invite = entry_hash(args.take("invite")?)?;
            let reason = match token(args.take("reason")?)? {
                "terms_changed" => VoidReason::TermsChanged,
                "archived" => VoidReason::Archived,
                "ended" if knows_archive(version) => VoidReason::Ended,
                _ => return Err(LinkError::Malformed),
            };
            let mut changed = ChangedTerms::default();
            if let Some(list) = args.take_opt("changed") {
                for item in parse_list(list, MAX_CHANGED_TERMS)? {
                    match token(item)? {
                        "name" => changed.name = true,
                        "topic" => changed.topic = true,
                        "tokens" => changed.tokens = true,
                        "money" => changed.money = true,
                        _ => return Err(LinkError::Malformed),
                    }
                }
            }
            args.finish()?;
            RoomOp::InviteVoid {
                invite,
                reason,
                changed,
            }
        }
        "answer" => decode_answer(args)?,
        "join_result" => decode_join_result(args)?,
        "heads" => {
            let statement = object(
                args.take("statement")?,
                ObjectKind::Statement,
                &mut ByteBudget(MAX_STATEMENT_BYTES),
            )?;
            args.finish()?;
            RoomOp::Heads { statement }
        }
        "pull" => RoomOp::Pull(decode_pull(args)?),
        "entries" => {
            let more = leaf(args.take("more")?)?;
            let entries = objects(
                args.take("entries")?,
                MAX_PAGE_OBJECTS,
                &mut ByteBudget(MAX_PAGE_BYTES),
            )?;
            args.finish()?;
            RoomOp::Entries { entries, more }
        }
        "push" => {
            let entries = objects(
                args.take("entries")?,
                MAX_PAGE_OBJECTS,
                &mut ByteBudget(MAX_PAGE_BYTES),
            )?;
            args.finish()?;
            if entries.is_empty() {
                return Err(LinkError::Malformed);
            }
            RoomOp::Push { entries }
        }
        "fetch" => decode_fetch(args)?,
        "body" => decode_body(args)?,
        "approval_detail" => approval::decode_detail(args)?,
        "fallback" => approval::decode_fallback(args)?,
        _ => return Err(LinkError::UnknownOperation),
    };
    Ok(op)
}

/// The closed set of operation names.
const OPERATIONS: [&str; 12] = [
    "invite",
    "invite_void",
    "answer",
    "join_result",
    "heads",
    "pull",
    "entries",
    "push",
    "fetch",
    "body",
    "approval_detail",
    "fallback",
];

/// Decode the link frame of a verified hop addressed to `local`.
///
/// The frame text is bounded before it is read, `v` is judged before anything else, the signed
/// `to` must be `local`, and the body must hold exactly one operation of the closed set with no
/// field this version does not define. Lists, pages and declared lengths are judged against
/// their bounds as they are read. Carried objects come out as the bytes that were sent.
///
/// This decides nothing about authority: whether the signer may send this operation for this
/// room is for the admission check that follows.
///
/// # Errors
///
/// The envelope is not a room frame or its body breaks any rule above.
pub fn decode_link(hop: &VerifiedHop, local: &PeerId) -> Result<RoomRequest, LinkError> {
    let envelope = hop.envelope();
    if envelope.header.kind != MessageKind::Room {
        return Err(LinkError::NotRoomFrame);
    }
    let Some(text) = envelope.body.as_str() else {
        return Err(LinkError::Malformed);
    };
    decode_text(text, local)
}

/// [`decode_link`] on the frame text alone, for a reader that holds no verified hop: the
/// fixtures of the wire capture decode what a sender wrote and compare it. It decides nothing
/// about authority, as [`decode_link`] does not.
///
/// # Errors
///
/// The text breaks any rule of [`decode_link`].
pub fn decode_link_text(text: &str, local: &PeerId) -> Result<RoomRequest, LinkError> {
    decode_text(text, local)
}

fn decode_text(text: &str, local: &PeerId) -> Result<RoomRequest, LinkError> {
    let bound = if text.starts_with(BODY_FRAME_PREFIX) {
        MAX_BODY_FRAME_BYTES
    } else {
        MAX_LINK_BODY_BYTES
    };
    if text.len() > bound {
        return Err(LinkError::Oversized);
    }
    let mut fields = parse_fields(text)?;
    // The destination is part of every link frame whatever its version (AD-2811): a frame for
    // another host is that, and never "needs a newer rustain".
    let to: PeerId = leaf(fields.take("to")?)?;
    if to != *local {
        return Err(LinkError::WrongDestination);
    }
    let version: u64 = leaf(fields.take("v")?)?;
    let version = u16::try_from(version)
        .ok()
        .filter(|version| Profile::for_genesis(*version).is_ok())
        .ok_or(LinkError::UnsupportedVersion)?;
    let room: RoomId = leaf(fields.take("room")?)?;
    let op = fields.take("op")?;
    fields.finish()?;
    Ok(RoomRequest {
        version,
        room,
        to,
        op: decode_op(op, &room, version)?,
    })
}

/// What the envelope of a frame shows of an invite to a room whose version this build does not
/// implement, and nothing more: the room, the version it needs and that the operation is an
/// `invite`. Nothing of the operation's body is read, since its meaning is a newer profile's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewerInvite {
    pub room: RoomId,
    /// The room protocol version the frame concerns, saturated at `u32::MAX`.
    pub version: u32,
}

/// The [`NewerInvite`] a verified hop shows, if it is an `invite` for this host to a room of a
/// version this build cannot serve. `None` for anything else, a frame for another host, a
/// supported version, another operation, or an envelope that is not the version-independent
/// shape (`to`, `v`, `room`, one `op`) and nothing besides.
#[must_use]
pub fn newer_invite(hop: &VerifiedHop, local: &PeerId) -> Option<NewerInvite> {
    let envelope = hop.envelope();
    if envelope.header.kind != MessageKind::Room {
        return None;
    }
    let text = envelope
        .body
        .as_str()
        .filter(|text| text.len() <= MAX_LINK_BODY_BYTES)?;
    let mut fields = parse_fields(text).ok()?;
    let to: PeerId = leaf(fields.take("to").ok()?).ok()?;
    if to != *local {
        return None;
    }
    let version: u64 = leaf(fields.take("v").ok()?).ok()?;
    if u16::try_from(version).is_ok_and(|version| Profile::for_genesis(version).is_ok()) {
        return None;
    }
    let room: RoomId = leaf(fields.take("room").ok()?).ok()?;
    let op = fields.take("op").ok()?;
    fields.finish().ok()?;
    let named = parse_fields(op.get()).ok()?;
    let [(name, _)] = named.items.as_slice() else {
        return None;
    };
    (name == "invite").then(|| NewerInvite {
        room,
        version: u32::try_from(version).unwrap_or(u32::MAX),
    })
}

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

fn object_value(bytes: &ObjectBytes) -> Value {
    Value::String(URL_SAFE_NO_PAD.encode(bytes.as_bytes()))
}

fn within(count: usize, max: usize) -> Result<(), LinkError> {
    if count > max {
        return Err(LinkError::ListTooLong);
    }
    Ok(())
}

fn spend_all<'a>(
    budget: &mut ByteBudget,
    objects: impl IntoIterator<Item = &'a ObjectBytes>,
) -> Result<(), LinkError> {
    objects
        .into_iter()
        .try_for_each(|object| budget.spend(object.as_bytes().len()))
}

fn objects_value(list: &[ObjectBytes], budget: &mut ByteBudget) -> Result<Value, LinkError> {
    within(list.len(), MAX_PAGE_OBJECTS)?;
    spend_all(budget, list)?;
    Ok(Value::Array(list.iter().map(object_value).collect()))
}

impl RoomOp {
    fn to_value(&self, room: &RoomId) -> Result<Value, LinkError> {
        let (name, args) = match self {
            Self::Invite(invite) => {
                let mut budget = ByteBudget(MAX_PAGE_BYTES);
                spend_all(&mut budget, [&invite.genesis, &invite.invite])?;
                if Hash32::of(invite.genesis.as_bytes()) != *room.as_hash() {
                    return Err(LinkError::RoomMismatch);
                }
                check_text(&invite.terms.name, MAX_NAME_BYTES, false)?;
                check_text(&invite.terms.topic, MAX_TOPIC_BYTES, true)?;
                within(invite.roster.len(), MAX_ROSTER)?;
                let roster = invite
                    .roster
                    .iter()
                    .map(|line| {
                        check_text(&line.operator_label, MAX_LABEL_BYTES, false)?;
                        check_text(&line.agent_name, MAX_LABEL_BYTES, false)?;
                        Ok(json!({
                            "peer": line.peer,
                            "operator": line.operator_label,
                            "agent": line.agent_name,
                        }))
                    })
                    .collect::<Result<Vec<_>, LinkError>>()?;
                (
                    "invite",
                    json!({
                        "genesis": object_value(&invite.genesis),
                        "closure": objects_value(&invite.closure, &mut budget)?,
                        "invite": object_value(&invite.invite),
                        "terms": {
                            "name": invite.terms.name,
                            "topic": invite.terms.topic,
                            "budget": invite.terms.budget,
                        },
                        "roster": roster,
                    }),
                )
            }
            Self::InviteVoid {
                invite,
                reason,
                changed,
            } => {
                let mut args = Map::new();
                args.insert("invite".to_owned(), json!(invite));
                args.insert(
                    "reason".to_owned(),
                    json!(match reason {
                        VoidReason::TermsChanged => "terms_changed",
                        VoidReason::Archived => "archived",
                        VoidReason::Ended => "ended",
                    }),
                );
                if !changed.is_empty() {
                    args.insert("changed".to_owned(), json!(changed.names()));
                }
                ("invite_void", Value::Object(args))
            }
            Self::Answer { invite, answer } => {
                let mut args = Map::new();
                args.insert("invite".to_owned(), json!(invite));
                match answer {
                    Answer::Accept(statement) => {
                        args.insert("accept".to_owned(), object_value(statement));
                    }
                    Answer::Decline(reason) => {
                        args.insert(
                            "decline".to_owned(),
                            json!(match reason {
                                DeclineReason::Declined => "declined",
                                DeclineReason::Unpriced => "unpriced",
                            }),
                        );
                    }
                }
                ("answer", Value::Object(args))
            }
            Self::JoinResult { invite, outcome } => {
                let mut args = Map::new();
                args.insert("invite".to_owned(), json!(invite));
                match outcome {
                    JoinOutcome::Joined { join, closure } => {
                        let mut budget = ByteBudget(MAX_PAGE_BYTES);
                        spend_all(&mut budget, [join])?;
                        args.insert("join".to_owned(), object_value(join));
                        args.insert("closure".to_owned(), objects_value(closure, &mut budget)?);
                    }
                    JoinOutcome::Refused(reason) => {
                        args.insert(
                            "refused".to_owned(),
                            json!(match reason {
                                JoinRefusal::Expired => "expired",
                                JoinRefusal::TermsChanged => "terms_changed",
                                JoinRefusal::Archived => "archived",
                                JoinRefusal::Ended => "ended",
                                JoinRefusal::NotAuthority => "not_authority",
                                JoinRefusal::RoomFull => "room_full",
                                JoinRefusal::TooManyMemberships => "too_many_memberships",
                            }),
                        );
                    }
                }
                ("join_result", Value::Object(args))
            }
            Self::Heads { statement } => ("heads", json!({ "statement": object_value(statement) })),
            Self::Pull(pull) => {
                within(pull.feeds.len(), MAX_PULL_FEEDS)?;
                within(pull.hashes.len(), MAX_PULL_HASHES)?;
                if usize::from(pull.max_objects) > MAX_PAGE_OBJECTS
                    || pull.max_bytes as usize > MAX_PAGE_BYTES
                {
                    return Err(LinkError::PageTooLarge);
                }
                if pull.max_objects == 0
                    || pull.max_bytes == 0
                    || (pull.feeds.is_empty() && pull.hashes.is_empty())
                    || pull
                        .feeds
                        .iter()
                        .any(|want| want.from_seq >= MAX_FEED_ENTRIES)
                {
                    return Err(LinkError::Malformed);
                }
                if pull
                    .feeds
                    .iter()
                    .any(|want| want.locator.len() > MAX_LOCATOR)
                {
                    return Err(LinkError::ListTooLong);
                }
                (
                    "pull",
                    json!({
                        "feeds": pull.feeds.iter().map(|want| json!({
                            "author": want.feed.author,
                            "membership": want.feed.membership,
                            "from": want.from_seq,
                            "locator": want.locator,
                        })).collect::<Vec<_>>(),
                        "hashes": pull.hashes,
                        "max_objects": pull.max_objects,
                        "max_bytes": pull.max_bytes,
                    }),
                )
            }
            Self::Entries { entries, more } => (
                "entries",
                json!({
                    "entries": objects_value(entries, &mut ByteBudget(MAX_PAGE_BYTES))?,
                    "more": more,
                }),
            ),
            Self::Push { entries } => {
                if entries.is_empty() {
                    return Err(LinkError::Malformed);
                }
                (
                    "push",
                    json!({ "entries": objects_value(entries, &mut ByteBudget(MAX_PAGE_BYTES))? }),
                )
            }
            Self::Fetch { hash } => ("fetch", json!({ "hash": hash })),
            Self::Body {
                hash,
                seq,
                last,
                bytes,
            } => {
                check_chunk(*seq, *last, bytes)?;
                (
                    "body",
                    json!({
                        "hash": hash,
                        "seq": seq,
                        "last": last,
                        "bytes": URL_SAFE_NO_PAD.encode(bytes),
                    }),
                )
            }
            Self::ApprovalDetail(detail) => approval::detail_value(detail)?,
            Self::Fallback(fallback) => approval::fallback_value(fallback),
        };
        let mut op = Map::new();
        op.insert(name.to_owned(), args);
        Ok(Value::Object(op))
    }
}

impl RoomRequest {
    /// The frame text: compact, sorted keys, within its bound.
    ///
    /// # Errors
    ///
    /// The version is not implemented here, or the operation is outside a bound the receiver
    /// would refuse it for.
    pub fn to_text(&self) -> Result<String, LinkError> {
        if Profile::for_genesis(self.version).is_err() {
            return Err(LinkError::UnsupportedVersion);
        }
        if matches!(self.op, RoomOp::Fetch { .. } | RoomOp::Body { .. })
            && !bodies_known(self.version)
        {
            return Err(LinkError::UnknownOperation);
        }
        if matches!(self.op, RoomOp::ApprovalDetail(_) | RoomOp::Fallback(_))
            && !approvals_known(self.version)
        {
            return Err(LinkError::UnknownOperation);
        }
        let frame = json!({
            "v": self.version,
            "room": self.room,
            "to": self.to,
            "op": self.op.to_value(&self.room)?,
        });
        let text = serde_json::to_string(&frame).map_err(|_| LinkError::Malformed)?;
        let bound = if matches!(self.op, RoomOp::Body { .. }) {
            MAX_BODY_FRAME_BYTES
        } else {
            MAX_LINK_BODY_BYTES
        };
        if text.len() > bound {
            return Err(LinkError::Oversized);
        }
        Ok(text)
    }
}

/// Sign `text` as one link frame of `room` from `signer`'s host, at the sender's next position
/// in its link feed. The sender and recipient ids are rooted at the signer's own `PeerId`, so
/// the frame can ask a receiver to materialize nothing outside it (AD-2811).
fn seal(
    signer: &AgentSigner,
    room: &RoomId,
    text: String,
    position: &FeedPosition,
    now_ms: i64,
) -> Result<AgentEnvelope<Value>, EncodeError> {
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    seal_with_nonce(signer, room, text, position, now_ms, nonce)
}

fn seal_with_nonce(
    signer: &AgentSigner,
    room: &RoomId,
    text: String,
    position: &FeedPosition,
    now_ms: i64,
    nonce: [u8; 12],
) -> Result<AgentEnvelope<Value>, EncodeError> {
    let local = signer.identity().peer_id.as_str();
    let sender = AgentId::from_peer_path(&format!("{local}/{LINK_SENDER_SUFFIX}"))
        .map_err(|_| LinkError::Malformed)?;
    let recipient = AgentId::from_peer_path(&format!("{local}/{LINK_RECIPIENT_SUFFIX}"))
        .map_err(|_| LinkError::Malformed)?;
    Ok(signer.sign(
        sender,
        recipient,
        CorrelationId::new(format!("room-{room}")),
        MessageKind::Room,
        String::new(),
        position.next_sequence,
        now_ms.saturating_add(LINK_FRAME_TTL_MS),
        format!("room-{now_ms}-{}", hex::encode(nonce)),
        position.prev_hash.clone(),
        Value::String(text),
    )?)
}

/// Build and sign the link frame for `request` at the sender's next position in its link feed.
/// `now_ms` is wall milliseconds, the unit of the frame path's validity window.
///
/// # Errors
///
/// The request breaks a bound a receiver would refuse it for, or signing fails.
pub fn encode_link(
    signer: &AgentSigner,
    request: &RoomRequest,
    position: &FeedPosition,
    now_ms: i64,
) -> Result<AgentEnvelope<Value>, EncodeError> {
    seal(signer, &request.room, request.to_text()?, position, now_ms)
}

/// [`encode_link`] with the nonce given instead of drawn. Ed25519 signing is deterministic, so
/// the same signer, request, position, time and nonce give the same frame byte for byte: the
/// wire fixtures are captured with it, and a replay protection needs [`encode_link`]'s random
/// nonce, never this.
///
/// # Errors
///
/// As [`encode_link`].
pub fn encode_link_with_nonce(
    signer: &AgentSigner,
    request: &RoomRequest,
    position: &FeedPosition,
    now_ms: i64,
    nonce: [u8; 12],
) -> Result<AgentEnvelope<Value>, EncodeError> {
    seal_with_nonce(
        signer,
        &request.room,
        request.to_text()?,
        position,
        now_ms,
        nonce,
    )
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
