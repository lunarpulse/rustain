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

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::MAX_FRAME_BYTES;

/// Mesh protocol version; any other value is refused without a reply.
pub const VERSION: u32 = 1;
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

/// Read one frame. A declared length above the cap is refused before allocating.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut length = [0u8; 4];
    reader.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame larger than the allowed size",
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    Ok(body)
}

/// Write one frame.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
) -> std::io::Result<()> {
    let length = u32::try_from(body.len())
        .ok()
        .filter(|length| *length as usize <= MAX_FRAME_BYTES)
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
