//! Share frames (ADR-26-4-01): the closed set of operations one paired host sends the other
//! about a guest link, and the strict decoder between those bytes and anything that acts on them.
//!
//! A frame is an ordinary signed `AgentEnvelope` of kind [`MessageKind::Share`](crate::domain::models::MessageKind::Share).
//! Its body is one JSON **string** holding the compact frame text, as the room link does: the
//! signature covers a re-serialization of the body, so a duplicated field inside a body object
//! would collapse before any share code could see it; as a string the text reaches
//! [`decode_share`] exactly as signed, and a duplicate is refused where it is read.
//!
//! ```text
//! {"op":{"<operation>":{..}},"to":"<destination peer>","v":1}
//! ```
//!
//! - `to` is the receiving `PeerId`, inside the signature.
//! - `op` holds exactly one operation of the closed set [`ShareOp`]; unknown operations and
//!   unknown fields are refused.
//! - `v` is [`SHARE_WIRE_VERSION`]; another one is refused as such before anything else is read.
//!
//! The body is judged against [`MAX_SHARE_BODY_BYTES`] before it is parsed, every list and text
//! against its own bound as it is decoded, and no error carries received content. The reply to
//! one frame is a short token ([`ShareReply`]) in the transport's frame answer; the snapshot and
//! the live entries travel as frames of their own, so a frame's 1,024-byte answer is never the
//! carrier.

use std::collections::HashSet;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use super::grant::Role;
use super::link::{HolderProof, LinkId, LinkSecret};
use crate::domain::models::{MAX_FRAME_ANSWER_BYTES, PeerId};

/// The version of the share protocol between two hosts.
pub const SHARE_WIRE_VERSION: u32 = 1;
/// The most bytes one snapshot or live entry travels in.
pub const MAX_CHUNK_BYTES: usize = 32 * 1024;
/// The most a holder is ever sent as the first load.
pub const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
/// The frame text, before anything in it is read: a full chunk as base64 and its envelope.
pub const MAX_SHARE_BODY_BYTES: usize = MAX_CHUNK_BYTES / 3 * 4 + 4 * 1024;
/// Life of a share frame, in wall milliseconds.
pub const SHARE_FRAME_TTL_MS: i64 = 60_000;
/// Last segment of the sender id of every share frame, rooted at the sender's own `PeerId`.
pub const SHARE_SENDER_SUFFIX: &str = "share-link";
/// Last segment of the recipient id of every share frame, rooted at the sender's own `PeerId`.
pub const SHARE_RECIPIENT_SUFFIX: &str = "share-link-peer";
/// A request or offer identifier.
pub const MAX_ID_BYTES: usize = 128;
/// The exact call or question shown in a private review.
pub const MAX_OFFER_TEXT_BYTES: usize = 16 * 1024;
/// Offered answers to a question: 2 to 8.
pub const MAX_CHOICES: usize = 8;
/// One offered answer's label.
pub const MAX_CHOICE_LABEL_BYTES: usize = 120;

const DUPLICATE: &str = "duplicate field";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ShareError {
    #[error("the share frame is too large")]
    TooLarge,
    #[error("the share frame is malformed")]
    Malformed,
    #[error("the share frame repeats a field")]
    DuplicateField,
    #[error("the share frame is of a version this build does not speak")]
    UnsupportedVersion,
    #[error("the share frame holds a value out of bounds")]
    OutOfBounds,
}

/// Where a snapshot or the live feed has got to: the snapshot's watermark and the last
/// contiguous entry the holder has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Cursor {
    pub snapshot: u64,
    pub seq: u64,
}

/// Text that is private to one reader: the exact call of a review, the words of a Say. It
/// serializes as the plain string it holds and prints as nothing but its length, so a frame
/// debug-printed into a log or an error line shows no part of it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrivateText(String);

impl PrivateText {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The text, for the one place that shows it to its reader or sends it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PrivateText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PrivateText({} bytes)", self.0.len())
    }
}

/// Bytes of a chunk or entry, on the wire as base64url, bounded by [`MAX_CHUNK_BYTES`] before
/// they are decoded.
#[derive(Clone, PartialEq, Eq)]
pub struct ChunkData(Vec<u8>);

impl ChunkData {
    pub fn new(bytes: Vec<u8>) -> Result<Self, ShareError> {
        if bytes.len() > MAX_CHUNK_BYTES {
            return Err(ShareError::OutOfBounds);
        }
        Ok(Self(bytes))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for ChunkData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChunkData({} bytes)", self.0.len())
    }
}

impl Serialize for ChunkData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for ChunkData {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Bounded;
        impl Visitor<'_> for Bounded {
            type Value = ChunkData;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("base64url bytes")
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<ChunkData, E> {
                if text.len() > MAX_CHUNK_BYTES / 3 * 4 + 4 {
                    return Err(E::custom("chunk out of bounds"));
                }
                let bytes = URL_SAFE_NO_PAD
                    .decode(text)
                    .map_err(|_| E::custom("damaged chunk"))?;
                ChunkData::new(bytes).map_err(|_| E::custom("chunk out of bounds"))
            }
        }
        deserializer.deserialize_str(Bounded)
    }
}

/// `Claim`: the target host's writer shows a link and a proof it made before; the issuer binds
/// the first valid claim to that proof and consumes the link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClaimBody {
    pub link: LinkId,
    pub secret: LinkSecret,
    pub proof: HolderProof,
}

/// `Resume`: the bound holder returns over a fresh connection, by proof and the last contiguous
/// cursor, never by the link. `generation` is the holder's connection generation; the issuer
/// fences every earlier one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResumeBody {
    pub link: LinkId,
    pub proof: HolderProof,
    pub generation: u64,
    pub cursor: Cursor,
}

/// `Pull`: the holder's credit. One chunk or entry in flight by construction: the next one is
/// sent when the one before is acknowledged by this cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PullBody {
    pub link: LinkId,
    pub proof: HolderProof,
    pub generation: u64,
    pub cursor: Cursor,
}

/// `Chunk` (issuer to holder): one ordered piece of the first load.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChunkBody {
    pub link: LinkId,
    pub snapshot: u64,
    pub index: u32,
    pub last: bool,
    pub data: ChunkData,
}

/// `Delta` (issuer to holder): one live entry, strictly after the snapshot's watermark.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeltaBody {
    pub link: LinkId,
    pub snapshot: u64,
    pub seq: u64,
    pub data: ChunkData,
}

/// `Counts` (issuer to holder): how many decisions wait, by kind, and nothing else about them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CountsBody {
    pub link: LinkId,
    pub ordinary: u16,
    pub elevated: u16,
    pub consent: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OfferKind {
    /// An ordinary tool call: `text` is the exact call, for the eligible holder only.
    Tool,
    /// An ordinary question with offered answers.
    Question,
}

/// One answer a question offers: the server's id and its label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OfferChoice {
    pub id: String,
    pub label: String,
}

/// `Offer` (issuer to holder): one ordinary dialog the holder may decide, with the exact call
/// shown privately. `request` and `offer` together name it in a [`DecideBody`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OfferBody {
    pub link: LinkId,
    pub request: String,
    pub offer: String,
    pub kind: OfferKind,
    pub text: PrivateText,
    /// 2 to 8 for a question; empty for a tool call.
    #[serde(default)]
    pub choices: Vec<OfferChoice>,
}

/// `Withdraw` (issuer to holder): an offer is over, because the dialog was decided anywhere,
/// went away, or the grant lost it. Carries the ids only; the holder closes its card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WithdrawBody {
    pub link: LinkId,
    pub request: String,
    pub offer: String,
}

/// What a holder answers: allow once or deny a tool call, or one offered answer of a question.
/// No always-allow value exists to be sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Decision {
    AllowOnce,
    Deny,
    Choose(String),
}

/// `Decide` (holder to issuer): the answer to one offer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecideBody {
    pub link: LinkId,
    pub proof: HolderProof,
    pub generation: u64,
    pub request: String,
    pub offer: String,
    pub decision: Decision,
}

/// `Stop` (holder to issuer): stop the turn the holder observed, and only that one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopBody {
    pub link: LinkId,
    pub proof: HolderProof,
    pub generation: u64,
    /// The turn generation the holder's confirmation named.
    pub turn: u64,
}

/// `Revoke` (holder to issuer): the holder gives its grant up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RevokeBody {
    pub link: LinkId,
    pub proof: HolderProof,
    pub generation: u64,
}

/// `Turn` (issuer to holder): the turn the watched agent is running that a stop can name, or
/// none. A number only: it is what a `Stop` of this link must carry back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnBody {
    pub link: LinkId,
    pub generation: Option<u64>,
}

/// Why a grant is over, as the issuer tells the holder. A silent partition is never one of
/// these: the holder shows it as disconnected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EndReason {
    LinkRevoked,
    PeerRevoked,
    SessionEnded,
    SharingOff,
    Restarted,
    WriterLeft,
}

/// `End` (issuer to holder): the grant is final; the old link opens nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EndBody {
    pub link: LinkId,
    pub why: EndReason,
}

/// The closed set of operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareOp {
    Claim(ClaimBody),
    Resume(ResumeBody),
    Pull(PullBody),
    Chunk(ChunkBody),
    Delta(DeltaBody),
    Counts(CountsBody),
    Offer(OfferBody),
    Decide(DecideBody),
    Stop(StopBody),
    Revoke(RevokeBody),
    End(EndBody),
    Turn(TurnBody),
    Withdraw(WithdrawBody),
}

impl ShareOp {
    /// The grant the frame is about.
    #[must_use]
    pub fn link(&self) -> LinkId {
        match self {
            Self::Claim(body) => body.link,
            Self::Resume(body) => body.link,
            Self::Pull(body) => body.link,
            Self::Chunk(body) => body.link,
            Self::Delta(body) => body.link,
            Self::Counts(body) => body.link,
            Self::Offer(body) => body.link,
            Self::Decide(body) => body.link,
            Self::Stop(body) => body.link,
            Self::Revoke(body) => body.link,
            Self::End(body) => body.link,
            Self::Turn(body) => body.link,
            Self::Withdraw(body) => body.link,
        }
    }

    /// Whether the holder sends it (the issuer answers it) rather than the issuer.
    #[must_use]
    pub fn from_holder(&self) -> bool {
        matches!(
            self,
            Self::Claim(_)
                | Self::Resume(_)
                | Self::Pull(_)
                | Self::Decide(_)
                | Self::Stop(_)
                | Self::Revoke(_)
        )
    }

    fn check(&self) -> Result<(), ShareError> {
        match self {
            Self::Offer(body) => {
                text_within(&body.request, MAX_ID_BYTES, false)?;
                text_within(&body.offer, MAX_ID_BYTES, false)?;
                text_within(body.text.expose(), MAX_OFFER_TEXT_BYTES, true)?;
                match body.kind {
                    OfferKind::Tool if !body.choices.is_empty() => Err(ShareError::OutOfBounds),
                    OfferKind::Tool => Ok(()),
                    OfferKind::Question => {
                        if !(2..=MAX_CHOICES).contains(&body.choices.len()) {
                            return Err(ShareError::OutOfBounds);
                        }
                        let mut seen = HashSet::new();
                        for choice in &body.choices {
                            text_within(&choice.id, MAX_ID_BYTES, false)?;
                            text_within(&choice.label, MAX_CHOICE_LABEL_BYTES, false)?;
                            if !seen.insert(choice.id.as_str()) {
                                return Err(ShareError::OutOfBounds);
                            }
                        }
                        Ok(())
                    }
                }
            }
            Self::Withdraw(body) => {
                text_within(&body.request, MAX_ID_BYTES, false)?;
                text_within(&body.offer, MAX_ID_BYTES, false)
            }
            Self::Decide(body) => {
                text_within(&body.request, MAX_ID_BYTES, false)?;
                text_within(&body.offer, MAX_ID_BYTES, false)?;
                match &body.decision {
                    Decision::Choose(id) => text_within(id, MAX_ID_BYTES, false),
                    Decision::AllowOnce | Decision::Deny => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }
}

/// A non-empty text of at most `max` bytes without control characters (newlines and tabs
/// allowed only where `multiline`).
fn text_within(text: &str, max: usize, multiline: bool) -> Result<(), ShareError> {
    let clean = text
        .chars()
        .all(|c| !c.is_control() || (multiline && (c == '\n' || c == '\t')));
    if text.is_empty() || text.len() > max || !clean {
        return Err(ShareError::OutOfBounds);
    }
    Ok(())
}

/// One decoded frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareFrame {
    pub to: PeerId,
    pub op: ShareOp,
}

#[derive(Serialize)]
struct Outgoing<'a> {
    op: &'a ShareOp,
    to: &'a PeerId,
    v: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming {
    op: ShareOp,
    to: PeerId,
    v: u32,
}

#[derive(Deserialize)]
struct Version {
    v: u32,
}

/// The frame text to sign and send.
pub fn encode_share(frame: &ShareFrame) -> Result<String, ShareError> {
    frame.op.check()?;
    let text = serde_json::to_string(&Outgoing {
        op: &frame.op,
        to: &frame.to,
        v: SHARE_WIRE_VERSION,
    })
    .map_err(|_| ShareError::Malformed)?;
    if text.len() > MAX_SHARE_BODY_BYTES {
        return Err(ShareError::TooLarge);
    }
    Ok(text)
}

/// The frame a signed body holds, or why it is refused. Nothing is read from a body larger than
/// [`MAX_SHARE_BODY_BYTES`], and no field may repeat.
pub fn decode_share(text: &str) -> Result<ShareFrame, ShareError> {
    if text.len() > MAX_SHARE_BODY_BYTES {
        return Err(ShareError::TooLarge);
    }
    refuse_repeats(text)?;
    let version: Version = serde_json::from_str(text).map_err(|_| ShareError::Malformed)?;
    if version.v != SHARE_WIRE_VERSION {
        return Err(ShareError::UnsupportedVersion);
    }
    let incoming: Incoming = serde_json::from_str(text).map_err(|_| ShareError::Malformed)?;
    if incoming.v != SHARE_WIRE_VERSION {
        return Err(ShareError::UnsupportedVersion);
    }
    incoming.op.check()?;
    Ok(ShareFrame {
        to: incoming.to,
        op: incoming.op,
    })
}

/// Walks the text once, refusing an object that repeats a key anywhere in it.
fn refuse_repeats(text: &str) -> Result<(), ShareError> {
    let mut reader = serde_json::Deserializer::from_str(text);
    match Unique.deserialize(&mut reader) {
        Ok(()) => reader.end().map_err(|_| ShareError::Malformed),
        Err(error) if error.to_string().contains(DUPLICATE) => Err(ShareError::DuplicateField),
        Err(_) => Err(ShareError::Malformed),
    }
}

struct Unique;

impl<'de> DeserializeSeed<'de> for Unique {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(UniqueVisitor)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom(DUPLICATE));
            }
            map.next_value_seed(Unique)?;
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(Unique)?.is_some() {}
        Ok(())
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
}

/// Why a frame was refused, in the words of the reply token. The sender is told no more than
/// this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareRefusal {
    /// Sharing is off, or this host serves no share frames.
    Off,
    /// The link is unknown, used, revoked or past its claim deadline.
    Expired,
    /// The sender is not the grant's audience, or the proof does not match.
    NotAudience,
    /// The grant was fenced: the session, the pairing or the writer is no longer the one it
    /// was minted for.
    Fenced,
    /// Another connection of this holder is current.
    Superseded,
    /// The operation is not one this role may do.
    NotPermitted,
    /// It named a turn that is not the one running now.
    Stale,
    /// A bound was passed (grants, credit, snapshot size).
    Overflow,
    /// The frame could not be read.
    Malformed,
    /// The frame is of a version this build does not speak.
    Unsupported,
}

impl ShareRefusal {
    /// Every refusal, for a reader that has to name them all.
    pub const ALL: [Self; 10] = [
        Self::Off,
        Self::Expired,
        Self::NotAudience,
        Self::Fenced,
        Self::Superseded,
        Self::NotPermitted,
        Self::Stale,
        Self::Overflow,
        Self::Malformed,
        Self::Unsupported,
    ];

    fn word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Expired => "expired",
            Self::NotAudience => "not-audience",
            Self::Fenced => "fenced",
            Self::Superseded => "superseded",
            Self::NotPermitted => "not-permitted",
            Self::Stale => "stale",
            Self::Overflow => "overflow",
            Self::Malformed => "malformed",
            Self::Unsupported => "unsupported",
        }
    }
}

impl From<ShareError> for ShareRefusal {
    fn from(error: ShareError) -> Self {
        match error {
            ShareError::UnsupportedVersion => Self::Unsupported,
            ShareError::TooLarge | ShareError::OutOfBounds => Self::Overflow,
            ShareError::Malformed | ShareError::DuplicateField => Self::Malformed,
        }
    }
}

/// What a claim or a resume granted, in the answer to it: the holder learns here, and nowhere
/// else, which role it holds and whether it may decide ordinary dialogs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantFacts {
    pub role: Role,
    pub dialogs: bool,
    /// The connection generation now current for this holder.
    pub generation: u64,
}

/// The answer to one share frame: accepted, accepted with what a claim granted, or refused
/// with one word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareReply {
    Accepted,
    Granted(GrantFacts),
    Refused(ShareRefusal),
}

const GRANTED_PREFIX: &str = "granted:";

impl ShareReply {
    /// The token that rides the frame answer; always within the transport's answer cap
    /// (the longest is `granted:control:d:18446744073709551615`).
    #[must_use]
    pub fn token(self) -> String {
        match self {
            Self::Accepted => "ok".to_owned(),
            Self::Granted(facts) => format!(
                "{GRANTED_PREFIX}{}:{}:{}",
                facts.role.word(),
                if facts.dialogs { "d" } else { "-" },
                facts.generation
            ),
            Self::Refused(why) => format!("refused:{}", why.word()),
        }
    }

    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        if token.len() > MAX_FRAME_ANSWER_BYTES {
            return None;
        }
        if token == "ok" {
            return Some(Self::Accepted);
        }
        if let Some(rest) = token.strip_prefix(GRANTED_PREFIX) {
            let mut parts = rest.split(':');
            let role = match parts.next()? {
                "view" => Role::View,
                "control" => Role::Control,
                _ => return None,
            };
            let dialogs = match parts.next()? {
                "d" => true,
                "-" => false,
                _ => return None,
            };
            let generation = parts.next()?;
            if parts.next().is_some()
                || generation.is_empty()
                || !generation.bytes().all(|b| b.is_ascii_digit())
                || (generation.len() > 1 && generation.starts_with('0'))
            {
                return None;
            }
            return Some(Self::Granted(GrantFacts {
                role,
                dialogs,
                generation: generation.parse().ok()?,
            }));
        }
        let word = token.strip_prefix("refused:")?;
        ShareRefusal::ALL
            .into_iter()
            .find(|why| why.word() == word)
            .map(Self::Refused)
    }
}
