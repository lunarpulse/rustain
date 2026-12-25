//! The initiating side of `content` and `receipt`: one connection, one frame,
//! never a retry.
//!
//! The initiator proves the listener before it writes anything but its hello:
//! the registered target is opened through the held registry, the connected
//! socket must name this UID and the PID that registration pinned, and the
//! listener's signature over the transcript must verify against the pinned key.
//! Only then does the initiator send its own proof and its one frame. The
//! outcome says what is known about that frame, and nothing is ever sent twice:
//! a caller that sees [`Outcome::Unknown`] must not resend.

use std::fs::File;

use ed25519_dalek::Signature;
use rand_core::{OsRng, RngCore};
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use super::fsx;
use super::registry::{self, Incarnation};
use super::server::MeshConfig;
use super::wire::{
    self, Addressed, Binding, Challenge, ContentAnswer, ContentFrame, EXCHANGE_VERSION,
    ExchangeHello, Operation, Proof, ReceiptAnswer, ReceiptFrame,
};
use crate::domain::models::conversation_delivery::SessionIncarnation;

/// Why no byte of the frame was written. Each reason proves the frame never left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotWritten {
    /// The frame is too large, or does not name this session and the target as
    /// its two ends.
    Frame,
    /// No verified registration names the target: missing, stale, unsafe or
    /// replaced.
    Target,
    /// A filesystem step failed operationally, so the target could not be judged.
    Unavailable,
    /// Nothing listens on the target's socket.
    Unreachable,
    /// The socket's kernel credentials are not this UID and the registered PID.
    Credentials,
    /// The listener closed, or failed to prove it holds the registered key.
    Refused,
    /// The deadline ran out before the frame was written.
    Deadline,
}

/// What an exchange established about its one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome<A> {
    /// The frame was not written, for this reason.
    NotWritten(NotWritten),
    /// The listener answered, and its signature over the answer verified.
    Answered(A),
    /// The frame may have been written and no verified answer came back.
    Unknown,
}

/// Send one content frame to the session `target`.
pub async fn send_content(
    registry: &File,
    own: &Incarnation,
    target: &str,
    frame: &ContentFrame,
) -> Outcome<ContentAnswer> {
    send_content_with(MeshConfig::default(), registry, own, target, frame).await
}

/// [`send_content`] with explicit credential and deadline parameters.
pub async fn send_content_with(
    config: MeshConfig,
    registry: &File,
    own: &Incarnation,
    target: &str,
    frame: &ContentFrame,
) -> Outcome<ContentAnswer> {
    send(config, registry, own, target, Operation::Content, frame).await
}

/// Send one receipt frame to the session `target`; the answer is whether it was
/// accepted.
pub async fn send_receipt(
    registry: &File,
    own: &Incarnation,
    target: &str,
    frame: &ReceiptFrame,
) -> Outcome<bool> {
    send_receipt_with(MeshConfig::default(), registry, own, target, frame).await
}

/// [`send_receipt`] with explicit credential and deadline parameters.
pub async fn send_receipt_with(
    config: MeshConfig,
    registry: &File,
    own: &Incarnation,
    target: &str,
    frame: &ReceiptFrame,
) -> Outcome<bool> {
    match send::<_, ReceiptAnswer>(config, registry, own, target, Operation::Receipt, frame).await {
        Outcome::Answered(answer) => Outcome::Answered(answer.accepted),
        Outcome::NotWritten(reason) => Outcome::NotWritten(reason),
        Outcome::Unknown => Outcome::Unknown,
    }
}

async fn send<F: Addressed, A: DeserializeOwned>(
    config: MeshConfig,
    registry: &File,
    own: &Incarnation,
    target: &str,
    op: Operation,
    frame: &F,
) -> Outcome<A> {
    let Some(target_id) = wire::decode_hex::<16>(target) else {
        return Outcome::NotWritten(NotWritten::Target);
    };
    let Ok(payload) = serde_json::to_vec(frame) else {
        return Outcome::NotWritten(NotWritten::Frame);
    };
    // The sealed frame, signature included, must fit the operation's cap.
    if !frame.is_within_bounds()
        || payload.len() + 64 > op.frame_limit()
        || frame.from_incarnation() != own.session()
        || frame.to_incarnation() != SessionIncarnation::from_bytes(target_id)
    {
        return Outcome::NotWritten(NotWritten::Frame);
    }
    if target == own.selector() {
        return Outcome::NotWritten(NotWritten::Target);
    }

    let mut written = false;
    let result = tokio::time::timeout(
        config.handshake_deadline,
        run(config, registry, own, target, op, &payload, &mut written),
    )
    .await;
    let answer = match result {
        Ok(Ok(answer)) => answer,
        Ok(Err(outcome)) => return outcome,
        Err(_) if written => return Outcome::Unknown,
        Err(_) => return Outcome::NotWritten(NotWritten::Deadline),
    };
    match serde_json::from_slice(&answer) {
        Ok(answer) => Outcome::Answered(answer),
        Err(_) => Outcome::Unknown,
    }
}

/// The exchange itself. `written` turns true before the first byte of the frame.
/// `Err` is a final outcome; `Ok` is a verified answer's bytes.
async fn run<A>(
    config: MeshConfig,
    registry: &File,
    own: &Incarnation,
    target: &str,
    op: Operation,
    payload: &[u8],
    written: &mut bool,
) -> Result<Vec<u8>, Outcome<A>> {
    let not_written = |reason| Err(Outcome::NotWritten(reason));
    let entry = match registry::open_entry(registry, target) {
        Ok(entry) => entry,
        Err(refusal) if refusal == fsx::IO => return not_written(NotWritten::Unavailable),
        Err(_) => return not_written(NotWritten::Target),
    };
    let mut stream = match UnixStream::connect(entry.socket_path()).await {
        Ok(stream) => stream,
        Err(error)
            if error.kind() == std::io::ErrorKind::ConnectionRefused
                || error.kind() == std::io::ErrorKind::NotFound =>
        {
            return not_written(NotWritten::Unreachable);
        }
        Err(_) => return not_written(NotWritten::Refused),
    };
    // The listener must be this account and the very process the registration
    // pinned, before anything is sent.
    match stream.peer_cred() {
        Ok(credentials)
            if credentials.uid() == config.expected_uid
                && credentials.pid() == i32::try_from(entry.pid).ok() => {}
        _ => return not_written(NotWritten::Credentials),
    }

    let own_selector = own.selector();
    let mut initiator_nonce = [0u8; 32];
    OsRng.fill_bytes(&mut initiator_nonce);
    let hello = ExchangeHello {
        v: EXCHANGE_VERSION,
        op: op.as_str().to_owned(),
        from: own_selector.clone(),
        to: target.to_owned(),
        nonce: hex::encode(initiator_nonce),
    };
    let Ok(hello) = serde_json::to_vec(&hello) else {
        return not_written(NotWritten::Frame);
    };
    if wire::write_frame(&mut stream, &hello).await.is_err() {
        return not_written(NotWritten::Refused);
    }

    let Ok(challenge) = wire::read_frame(&mut stream).await else {
        return not_written(NotWritten::Refused);
    };
    let Ok(challenge) = serde_json::from_slice::<Challenge>(&challenge) else {
        return not_written(NotWritten::Refused);
    };
    let (Some(responder_nonce), Some(signature)) = (
        wire::decode_hex::<32>(&challenge.nonce),
        wire::decode_hex::<64>(&challenge.sig),
    ) else {
        return not_written(NotWritten::Refused);
    };
    let binding = Binding {
        op,
        initiator: &own_selector,
        responder: target,
        initiator_nonce: &initiator_nonce,
        responder_nonce: &responder_nonce,
    };
    if entry
        .key
        .verify_strict(
            &binding.responder_proof(),
            &Signature::from_bytes(&signature),
        )
        .is_err()
    {
        return not_written(NotWritten::Refused);
    }

    // The listener is proven. Prove ourselves, then send the one frame.
    let proof = Proof {
        sig: hex::encode(own.sign(&binding.initiator_proof())),
    };
    let Ok(proof) = serde_json::to_vec(&proof) else {
        return not_written(NotWritten::Frame);
    };
    if wire::write_frame(&mut stream, &proof).await.is_err() {
        return not_written(NotWritten::Refused);
    }
    let sealed = wire::seal(&own.sign(&binding.frame(payload)), payload);
    *written = true;
    if wire::write_frame_within(&mut stream, &sealed, op.frame_limit())
        .await
        .is_err()
    {
        return Err(Outcome::Unknown);
    }

    let Ok(answer) = wire::read_frame(&mut stream).await else {
        return Err(Outcome::Unknown);
    };
    let Some((signature, answer)) = wire::unseal(&answer) else {
        return Err(Outcome::Unknown);
    };
    if entry
        .key
        .verify_strict(&binding.answer(answer), &Signature::from_bytes(&signature))
        .is_err()
    {
        return Err(Outcome::Unknown);
    }
    Ok(answer.to_vec())
}
