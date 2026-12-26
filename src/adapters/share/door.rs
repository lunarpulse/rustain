//! The two ends of the share frame's envelope (Story 26.4, ADR-26-4-01): the signing path a
//! sender seals a frame with, and the strict reading an ingress does of one it has already
//! verified; plus the door the ingress hands a read frame to.
//!
//! Like a room frame, a share frame is an ordinary signed `AgentEnvelope` whose body is one JSON
//! string holding the frame text ([`encode_share`]). Its sender and recipient ids are rooted
//! at the **sender's own** `PeerId` (`<peer>/share-link`, `<peer>/share-link-peer`), so the
//! envelope names no one else; the destination is inside the frame text, covered by the
//! signature. Reading a frame decides nothing about authority: that is the door's, with fresh
//! state, after the ingress has verified the signature, the signer and the replay position.

use async_trait::async_trait;
use serde_json::Value;

use super::wire::{
    SHARE_FRAME_TTL_MS, SHARE_RECIPIENT_SUFFIX, SHARE_SENDER_SUFFIX, ShareError, ShareFrame,
    ShareRefusal, ShareReply, decode_share, encode_share,
};
use crate::adapters::rap::AgentSigner;
use crate::domain::models::{
    AgentEnvelope, AgentId, CorrelationId, FeedPosition, MessageKind, PeerId,
};

/// Sign `frame` as `signer`'s next frame at `position` in its share feed to the frame's
/// destination. `now_ms` is wall milliseconds, the unit of the frame path's validity window.
///
/// # Errors
///
/// The frame breaks a bound its receiver would refuse it for, or signing fails.
pub fn seal_share(
    signer: &AgentSigner,
    frame: &ShareFrame,
    position: &FeedPosition,
    now_ms: i64,
) -> Result<AgentEnvelope<Value>, ShareError> {
    let mut nonce = [0u8; 12];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut nonce);
    seal_share_with_nonce(signer, frame, position, now_ms, nonce)
}

/// [`seal_share`] with the nonce given instead of drawn. Ed25519 signing is deterministic, so
/// the same inputs give the same frame byte for byte: wire fixtures are captured with it, and
/// replay protection needs [`seal_share`]'s random nonce, never this.
///
/// # Errors
///
/// As [`seal_share`].
pub fn seal_share_with_nonce(
    signer: &AgentSigner,
    frame: &ShareFrame,
    position: &FeedPosition,
    now_ms: i64,
    nonce: [u8; 12],
) -> Result<AgentEnvelope<Value>, ShareError> {
    let text = encode_share(frame)?;
    let local = signer.identity().peer_id.as_str();
    let sender = AgentId::from_peer_path(&format!("{local}/{SHARE_SENDER_SUFFIX}"))
        .map_err(|_| ShareError::Malformed)?;
    let recipient = AgentId::from_peer_path(&format!("{local}/{SHARE_RECIPIENT_SUFFIX}"))
        .map_err(|_| ShareError::Malformed)?;
    signer
        .sign(
            sender,
            recipient,
            CorrelationId::new(format!("share-{}", frame.op.link().display_id())),
            MessageKind::Share,
            String::new(),
            position.next_sequence,
            now_ms.saturating_add(SHARE_FRAME_TTL_MS),
            format!("share-{now_ms}-{}", hex::encode(nonce)),
            position.prev_hash.clone(),
            Value::String(text),
        )
        .map_err(|_| ShareError::Malformed)
}

/// The frame a verified envelope holds, or why it is refused: it must be a share envelope whose
/// body is one string, strictly decoded ([`decode_share`]), and addressed to `local` inside
/// the signature.
///
/// # Errors
///
/// The refusal word the sender is told; nothing received is echoed.
pub fn read_share(
    envelope: &AgentEnvelope<Value>,
    local: &PeerId,
) -> Result<ShareFrame, ShareRefusal> {
    if envelope.header.kind != MessageKind::Share {
        return Err(ShareRefusal::Malformed);
    }
    let text = envelope.body.as_str().ok_or(ShareRefusal::Malformed)?;
    let frame = decode_share(text).map_err(ShareRefusal::from)?;
    if frame.to != *local {
        return Err(ShareRefusal::Malformed);
    }
    Ok(frame)
}

/// What an ingress hands a verified, read share frame to. The door owns every judgment of
/// authority: the ingress has proven only who signed it and that it is not a replay.
#[async_trait]
pub trait ShareDoor: Send + Sync {
    /// Whether sharing is on now. Read afresh for each frame, off the runtime's threads:
    /// turning it off ends service with the next one.
    async fn enabled(&self) -> bool;

    /// Judge and apply one frame from the paired peer `from` (the verified signer). The
    /// answer is the whole reply the sender gets.
    async fn handle(&self, from: &PeerId, frame: ShareFrame) -> ShareReply;
}
