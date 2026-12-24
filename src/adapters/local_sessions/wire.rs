//! The mesh wire: one bounded request, one signed reply.
//!
//! Frames are a 4-byte big-endian length followed by a JSON body of at most
//! [`MAX_FRAME_BYTES`](super::MAX_FRAME_BYTES). A declared length above the cap
//! is refused before any body is allocated.
//!
//! The listing exchange is read-only: the lister sends a [`Hello`] naming the
//! single operation `status` and a fresh 32-byte nonce; the daemon answers with
//! its selector, its `busy`/`idle` state and an Ed25519 signature over a
//! role-, operation- and version-separated message that binds the nonce, the
//! selector and the state. The lister verifies it against the public key it
//! pinned from the opened registration, so neither a replayed reply nor an
//! impostor on a stale path can pass.
//!
//! The daemon-to-daemon operations `content` and `receipt` (version 2) run a
//! mutual proof over one transcript before the single frame; see
//! [`Binding`]. Their hello, proofs, receipt and answers keep the 4 KiB cap; only
//! a content frame, read after both proofs, may be [`MAX_CONTENT_FRAME_BYTES`].

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{MAX_CONTENT_FRAME_BYTES, MAX_FRAME_BYTES};
use crate::domain::models::conversation_delivery::{
    AskAddressee, DeliveryMode, DeliveryReceipt, MAX_BODY_BYTES, MessageId, SessionIncarnation,
    ThreadId,
};

/// Version of the status exchange; any other value is refused without a reply.
pub const VERSION: u32 = 1;
/// Version of the daemon-to-daemon exchange (`content`, `receipt`), bound into
/// every signature of it.
pub const EXCHANGE_VERSION: u32 = 2;
/// The only operation the listing exchange carries.
pub const OP_STATUS: &str = "status";
/// Role string bound into every signature: a listing client, not a daemon sender.
pub const ROLE_LISTER: &str = "lister";

/// A session's turn-owner state, the only live fact discovery projects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SessionState {
    Idle,
    Busy,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Busy => "busy",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "idle" => Some(Self::Idle),
            "busy" => Some(Self::Busy),
            _ => None,
        }
    }
}

/// The lister's request.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub v: u32,
    pub op: String,
    /// 32 random bytes, lowercase hex.
    pub nonce: String,
}

/// The daemon's reply.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusReply {
    pub v: u32,
    pub selector: String,
    pub state: String,
    /// Ed25519 signature over [`challenge`], lowercase hex.
    pub sig: String,
}

/// The exact bytes the daemon signs and the lister verifies.
pub fn challenge(nonce: &[u8; 32], selector: &str, state: SessionState) -> Vec<u8> {
    let mut message = Vec::with_capacity(160);
    message.extend_from_slice(b"rustain-local-sessions/v");
    message.extend_from_slice(VERSION.to_string().as_bytes());
    message.extend_from_slice(b"\0role=");
    message.extend_from_slice(ROLE_LISTER.as_bytes());
    message.extend_from_slice(b"\0op=");
    message.extend_from_slice(OP_STATUS.as_bytes());
    message.push(0);
    message.extend_from_slice(nonce);
    message.push(0);
    message.extend_from_slice(selector.as_bytes());
    message.push(0);
    message.extend_from_slice(state.as_str().as_bytes());
    message
}

/// Read one frame of at most [`MAX_FRAME_BYTES`].
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    read_frame_within(reader, MAX_FRAME_BYTES).await
}

/// Read one frame of at most `max` bytes. A declared length above it is refused
/// before allocating.
pub async fn read_frame_within<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<Vec<u8>> {
    let mut length = [0u8; 4];
    reader.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame larger than the allowed size",
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    Ok(body)
}

/// Write one frame of at most [`MAX_FRAME_BYTES`].
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
) -> std::io::Result<()> {
    write_frame_within(writer, body, MAX_FRAME_BYTES).await
}

/// Write one frame of at most `max` bytes.
pub async fn write_frame_within<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
    max: usize,
) -> std::io::Result<()> {
    let length = u32::try_from(body.len())
        .ok()
        .filter(|length| *length as usize <= max)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "frame larger than the allowed size",
            )
        })?;
    writer.write_all(&length.to_be_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

/// Decode a lowercase-hex string of exactly `N` bytes.
pub fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    hex::decode(text).ok()?.try_into().ok()
}

// ── The daemon-to-daemon exchange ───────────────────────────────────────────
//
// connect · hello(from, to, op, nonce) → responder proof(nonce) · initiator
// proof · one signed frame → signed answer. Every signature covers the same
// transcript, so none of them can be carried to another connection, operation,
// pair of sessions or nonce.

/// A daemon-to-daemon operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Content,
    Receipt,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::Receipt => "receipt",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "content" => Some(Self::Content),
            "receipt" => Some(Self::Receipt),
            _ => None,
        }
    }

    /// The largest wire frame the operation's one frame may be.
    pub fn frame_limit(self) -> usize {
        match self {
            Self::Content => MAX_CONTENT_FRAME_BYTES,
            Self::Receipt => MAX_FRAME_BYTES,
        }
    }
}

/// The version and operation every hello starts with; the rest of the hello is
/// read by the operation's own strict type.
#[derive(Debug, Deserialize)]
pub struct Head {
    pub v: u32,
    pub op: String,
}

/// The initiator's request of a daemon-to-daemon operation.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeHello {
    pub v: u32,
    pub op: String,
    /// The initiator's own selector.
    pub from: String,
    /// The selector it addresses.
    pub to: String,
    /// 32 random bytes, lowercase hex.
    pub nonce: String,
}

/// The listener's proof: its own fresh nonce and its signature.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Challenge {
    pub nonce: String,
    pub sig: String,
}

/// The initiator's proof, sent only after the listener's verified.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub sig: String,
}

/// Everything one connection's signatures bind: version, operation, both roles
/// with their selectors, and both nonces.
#[derive(Debug, Clone, Copy)]
pub struct Binding<'a> {
    pub op: Operation,
    pub initiator: &'a str,
    pub responder: &'a str,
    pub initiator_nonce: &'a [u8; 32],
    pub responder_nonce: &'a [u8; 32],
}

impl Binding<'_> {
    fn transcript(&self, statement: &str) -> Vec<u8> {
        let mut message = Vec::with_capacity(256);
        message.extend_from_slice(b"rustain-local-sessions/v");
        message.extend_from_slice(EXCHANGE_VERSION.to_string().as_bytes());
        message.extend_from_slice(b"\0op=");
        message.extend_from_slice(self.op.as_str().as_bytes());
        message.extend_from_slice(b"\0initiator=");
        message.extend_from_slice(self.initiator.as_bytes());
        message.extend_from_slice(b"\0responder=");
        message.extend_from_slice(self.responder.as_bytes());
        message.extend_from_slice(b"\0initiator_nonce=");
        message.extend_from_slice(self.initiator_nonce);
        message.extend_from_slice(b"\0responder_nonce=");
        message.extend_from_slice(self.responder_nonce);
        message.extend_from_slice(b"\0statement=");
        message.extend_from_slice(statement.as_bytes());
        message
    }

    /// What the listener signs to prove itself.
    pub fn responder_proof(&self) -> Vec<u8> {
        self.transcript("responder-proof")
    }

    /// What the initiator signs to prove itself, before its frame is read.
    pub fn initiator_proof(&self) -> Vec<u8> {
        self.transcript("initiator-proof")
    }

    /// What the initiator signs over its one frame.
    pub fn frame(&self, frame: &[u8]) -> Vec<u8> {
        let mut message = self.transcript("initiator-frame");
        message.push(0);
        message.extend_from_slice(&Sha256::digest(frame));
        message
    }

    /// What the listener signs over its answer.
    pub fn answer(&self, answer: &[u8]) -> Vec<u8> {
        let mut message = self.transcript("responder-answer");
        message.push(0);
        message.extend_from_slice(&Sha256::digest(answer));
        message
    }
}

/// A signed payload on the wire: 64 signature bytes, then the payload exactly as
/// signed, so no canonical form is ever needed.
pub fn seal(signature: &[u8; 64], payload: &[u8]) -> Vec<u8> {
    let mut sealed = Vec::with_capacity(64 + payload.len());
    sealed.extend_from_slice(signature);
    sealed.extend_from_slice(payload);
    sealed
}

/// Split a [`seal`]ed frame.
pub fn unseal(sealed: &[u8]) -> Option<([u8; 64], &[u8])> {
    let (signature, payload) = sealed.split_at_checked(64)?;
    Some((signature.try_into().ok()?, payload))
}

/// The parent an intent names: thread, message and the two incarnations. The
/// principals come from the verified registrations, never from a frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParentRef {
    pub thread: ThreadId,
    pub message: MessageId,
    pub asker_incarnation: SessionIncarnation,
    pub addressee_incarnation: SessionIncarnation,
}

/// What a content frame is, typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameIntent {
    Ask(AskAddressee),
    Reply(ParentRef),
    Text,
}

/// One message from the initiator's session to the listener's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentFrame {
    pub thread: ThreadId,
    pub message: MessageId,
    pub mode: DeliveryMode,
    pub intent: FrameIntent,
    pub from_incarnation: SessionIncarnation,
    pub to_incarnation: SessionIncarnation,
    pub lifetime_ms: u64,
    pub body: String,
}

/// Later evidence about an earlier message, sent back by the receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptFrame {
    pub thread: ThreadId,
    pub message: MessageId,
    pub from_incarnation: SessionIncarnation,
    pub to_incarnation: SessionIncarnation,
    pub receipt: DeliveryReceipt,
}

/// The receiver's verdict on a content frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentAnswer {
    pub receipt: DeliveryReceipt,
}

/// The receiver's answer to a receipt frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptAnswer {
    pub accepted: bool,
}

/// A frame that names the two sessions it travels between.
pub trait Addressed: Serialize + DeserializeOwned {
    /// Whether the frame's own claims are within bounds.
    fn is_within_bounds(&self) -> bool;
    fn from_incarnation(&self) -> SessionIncarnation;
    fn to_incarnation(&self) -> SessionIncarnation;
}

impl Addressed for ContentFrame {
    fn is_within_bounds(&self) -> bool {
        self.body.len() <= MAX_BODY_BYTES
    }

    fn from_incarnation(&self) -> SessionIncarnation {
        self.from_incarnation
    }

    fn to_incarnation(&self) -> SessionIncarnation {
        self.to_incarnation
    }
}

impl Addressed for ReceiptFrame {
    fn is_within_bounds(&self) -> bool {
        true
    }

    fn from_incarnation(&self) -> SessionIncarnation {
        self.from_incarnation
    }

    fn to_incarnation(&self) -> SessionIncarnation {
        self.to_incarnation
    }
}

/// Decode a frame and require it to be from `from` to `to`, within bounds.
pub fn decode_addressed<F: Addressed>(
    bytes: &[u8],
    from: SessionIncarnation,
    to: SessionIncarnation,
) -> Option<F> {
    let frame: F = serde_json::from_slice(bytes).ok()?;
    (frame.is_within_bounds() && frame.from_incarnation() == from && frame.to_incarnation() == to)
        .then_some(frame)
}
