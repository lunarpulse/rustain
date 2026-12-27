//! Status frames (Story 26.5, U2): the closed set of operations one paired host uses to tell
//! another what state one of its sessions is in, and the strict decoder between those bytes and
//! anything that acts on them.
//!
//! A status frame says **state, never authority**: an enum for the state, an enum for the
//! reason, and optionally what the session has spent and what it may spend. It carries no
//! prompt, no title, no path, no decision id and nothing a recipient could answer with. It is
//! not a conversation message and not a room entry: it is an ordinary signed `AgentEnvelope`
//! of kind [`MessageKind::Status`], on the paired feed, with its own bounded family and version.
//!
//! The body is one JSON **string** holding the compact frame text, as the share and room
//! frames do, so a duplicate field is refused where it is read:
//!
//! ```text
//! {"op":{"<operation>":{..}},"to":"<destination peer>","v":1}
//! ```
//!
//! - `to` is the receiving `PeerId`, inside the signature.
//! - `op` holds exactly one operation of the closed set [`StatusOp`]; unknown operations and
//!   unknown fields are refused.
//! - `v` is [`STATUS_WIRE_VERSION`]; another one is refused as such before anything else is read.
//!
//! The collector asks ([`StatusOp::Subscribe`]) and the reporter answers in the frame answer
//! with a full current summary ([`StatusReply::Snapshot`]); after that the reporter sends
//! replacements ([`StatusOp::Report`]). Either side ends it ([`StatusOp::End`]). Every reply is
//! a short token within the transport's answer cap.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use thiserror::Error;

use super::{AgentSigner, FeedLanes, entry_hash};
use crate::domain::models::{
    AgentEnvelope, AgentId, CorrelationId, FeedPosition, MAX_FRAME_ANSWER_BYTES, MessageKind,
    PeerId,
};
use crate::domain::ports::PeerTransport;

/// The version of the status protocol between two hosts.
pub const STATUS_WIRE_VERSION: u32 = 1;
/// The frame text, before anything in it is read. Every field is an enum, a number or a
/// bounded id, so a report is far smaller; this is the cap, not the size.
pub const MAX_STATUS_BODY_BYTES: usize = 4 * 1024;
/// Life of a status frame, in wall milliseconds.
pub const STATUS_FRAME_TTL_MS: i64 = 60_000;
/// Last segment of the sender id of every status frame, rooted at the sender's own `PeerId`.
pub const STATUS_SENDER_SUFFIX: &str = "roster-status";
/// Last segment of the recipient id of every status frame, rooted at the sender's own `PeerId`.
pub const STATUS_RECIPIENT_SUFFIX: &str = "roster-status-peer";
/// The longest session name.
pub const MAX_SESSION_BYTES: usize = 128;
/// The largest amount either price field may hold: a million dollars, in millionths.
pub const MAX_MICROS: u64 = 1_000_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum StatusError {
    #[error("the status frame is too large")]
    TooLarge,
    #[error("the status frame is malformed")]
    Malformed,
    #[error("the status frame is of a version this build does not speak")]
    UnsupportedVersion,
    #[error("the status frame holds a value out of bounds")]
    OutOfBounds,
}

/// The name of one server session, as the operator wrote it in the configuration of both
/// hosts: 1 to [`MAX_SESSION_BYTES`] of letters, digits, `-`, `_`, `.` and `:`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct StatusSession(String);

impl StatusSession {
    /// # Errors
    /// [`StatusError::OutOfBounds`]: empty, too long, or a character outside the set.
    pub fn parse(text: &str) -> Result<Self, StatusError> {
        let clean = text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
        if text.is_empty() || text.len() > MAX_SESSION_BYTES || !clean {
            return Err(StatusError::OutOfBounds);
        }
        Ok(Self(text.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StatusSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for StatusSession {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(|_| serde::de::Error::custom("session out of bounds"))
    }
}

/// What a session is doing, and no more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StatusState {
    Working,
    Blocked,
    Finished,
    Failed,
}

/// Why a session is blocked or failed. Only a word: what exactly it waits for stays on its
/// host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StatusReason {
    Permission,
    Question,
    Peer,
    Error,
}

/// One full report of one session. `spend` and `allowance` are millionths of a dollar; absent
/// is not zero: `Some(0)` is `$0.00`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatusSummary {
    pub state: StatusState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<StatusReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance: Option<u64>,
}

impl StatusSummary {
    /// The same report with both price fields withdrawn.
    #[must_use]
    pub fn without_cost(self) -> Self {
        Self {
            spend: None,
            allowance: None,
            ..self
        }
    }

    /// Whether the report may travel: a reason only where it can apply, prices within bound.
    ///
    /// # Errors
    /// [`StatusError::OutOfBounds`].
    pub fn check(&self) -> Result<(), StatusError> {
        let reason_fits = match (self.state, self.reason) {
            (_, None) => true,
            (StatusState::Blocked, Some(reason)) => reason != StatusReason::Error,
            (StatusState::Failed, Some(reason)) => reason == StatusReason::Error,
            (StatusState::Working | StatusState::Finished, Some(_)) => false,
        };
        let priced = [self.spend, self.allowance]
            .into_iter()
            .flatten()
            .all(|micros| micros <= MAX_MICROS);
        if reason_fits && priced {
            Ok(())
        } else {
            Err(StatusError::OutOfBounds)
        }
    }
}

/// `Subscribe` (collector to reporter): show me this session. `epoch` is the collector's own
/// number for this subscription; a renewal repeats it, a new connection takes a new one.
/// `cost` is whether the collector wants prices at all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatusScope {
    pub session: StatusSession,
    pub epoch: u64,
    pub cost: bool,
}

/// `Report` (reporter to collector): the whole current summary again. `incarnation` names the
/// session instance and `seq` orders reports within one subscription: a replacement older than
/// the one held is dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatusUpdate {
    pub session: StatusSession,
    pub epoch: u64,
    pub incarnation: u64,
    pub seq: u64,
    pub summary: StatusSummary,
}

/// `End` (either side): this subscription is over. Nothing says why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatusEnd {
    pub session: StatusSession,
    pub epoch: u64,
}

/// The closed set of operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StatusOp {
    Subscribe(StatusScope),
    Report(StatusUpdate),
    End(StatusEnd),
}

impl StatusOp {
    #[must_use]
    pub fn session(&self) -> &StatusSession {
        match self {
            Self::Subscribe(body) => &body.session,
            Self::Report(body) => &body.session,
            Self::End(body) => &body.session,
        }
    }

    fn check(&self) -> Result<(), StatusError> {
        match self {
            Self::Report(body) => body.summary.check(),
            Self::Subscribe(_) | Self::End(_) => Ok(()),
        }
    }
}

/// One decoded frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusFrame {
    pub to: PeerId,
    pub op: StatusOp,
}

#[derive(Serialize)]
struct Outgoing<'a> {
    op: &'a StatusOp,
    to: &'a PeerId,
    v: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming {
    op: StatusOp,
    to: PeerId,
    v: u32,
}

#[derive(Deserialize)]
struct Version {
    v: u32,
}

/// The frame text to sign and send.
///
/// # Errors
/// The frame breaks a bound its receiver would refuse it for.
pub fn encode_status(frame: &StatusFrame) -> Result<String, StatusError> {
    frame.op.check()?;
    let text = serde_json::to_string(&Outgoing {
        op: &frame.op,
        to: &frame.to,
        v: STATUS_WIRE_VERSION,
    })
    .map_err(|_| StatusError::Malformed)?;
    if text.len() > MAX_STATUS_BODY_BYTES {
        return Err(StatusError::TooLarge);
    }
    Ok(text)
}

/// The frame a signed body holds, or why it is refused. Nothing is read from a body larger
/// than [`MAX_STATUS_BODY_BYTES`]. A repeated field is refused by the derived decoders: no
/// field of a status frame is a free-form map.
///
/// # Errors
/// [`StatusError`]; nothing received is echoed.
pub fn decode_status(text: &str) -> Result<StatusFrame, StatusError> {
    if text.len() > MAX_STATUS_BODY_BYTES {
        return Err(StatusError::TooLarge);
    }
    let version: Version = serde_json::from_str(text).map_err(|_| StatusError::Malformed)?;
    if version.v != STATUS_WIRE_VERSION {
        return Err(StatusError::UnsupportedVersion);
    }
    let incoming: Incoming = serde_json::from_str(text).map_err(|_| StatusError::Malformed)?;
    incoming.op.check()?;
    Ok(StatusFrame {
        to: incoming.to,
        op: incoming.op,
    })
}

/// Why a frame was refused, in the words of the reply token. The sender is told no more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusRefusal {
    /// Status is off on this host, or it serves no status frames.
    Off,
    /// No opt-in for this peer and session, or the peer is not paired.
    NotPermitted,
    /// This host already serves as many subscriptions as it will.
    Busy,
    /// There is no such subscription now: unknown, ended, expired, or of another session
    /// instance. A fresh subscription is needed.
    Stale,
    /// A bound was passed.
    Overflow,
    /// The frame could not be read.
    Malformed,
    /// The frame is of a version this build does not speak.
    Unsupported,
}

impl StatusRefusal {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::NotPermitted,
        Self::Busy,
        Self::Stale,
        Self::Overflow,
        Self::Malformed,
        Self::Unsupported,
    ];

    fn word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::NotPermitted => "not-permitted",
            Self::Busy => "busy",
            Self::Stale => "stale",
            Self::Overflow => "overflow",
            Self::Malformed => "malformed",
            Self::Unsupported => "unsupported",
        }
    }
}

impl From<StatusError> for StatusRefusal {
    fn from(error: StatusError) -> Self {
        match error {
            StatusError::UnsupportedVersion => Self::Unsupported,
            StatusError::TooLarge | StatusError::OutOfBounds => Self::Overflow,
            StatusError::Malformed => Self::Malformed,
        }
    }
}

/// The full current summary a subscription is answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatusSnapshot {
    pub incarnation: u64,
    pub seq: u64,
    pub summary: StatusSummary,
}

/// The answer to one status frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusReply {
    Accepted,
    Snapshot(StatusSnapshot),
    Refused(StatusRefusal),
}

const SNAPSHOT_PREFIX: &str = "snapshot:";

impl StatusReply {
    /// The token that rides the frame answer; always within the transport's answer cap.
    #[must_use]
    pub fn token(self) -> String {
        match self {
            Self::Accepted => "ok".to_owned(),
            Self::Snapshot(snapshot) => format!(
                "{SNAPSHOT_PREFIX}{}",
                serde_json::to_string(&snapshot).unwrap_or_default()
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
        if let Some(rest) = token.strip_prefix(SNAPSHOT_PREFIX) {
            let snapshot: StatusSnapshot = serde_json::from_str(rest).ok()?;
            snapshot.summary.check().ok()?;
            return Some(Self::Snapshot(snapshot));
        }
        let word = token.strip_prefix("refused:")?;
        StatusRefusal::ALL
            .into_iter()
            .find(|why| why.word() == word)
            .map(Self::Refused)
    }
}

/// Sign `frame` as `signer`'s next frame at `position` in its feed to the frame's destination.
/// `now_ms` is wall milliseconds, the unit of the frame path's validity window.
///
/// # Errors
/// The frame breaks a bound its receiver would refuse it for, or signing fails.
pub fn seal_status(
    signer: &AgentSigner,
    frame: &StatusFrame,
    position: &FeedPosition,
    now_ms: i64,
) -> Result<AgentEnvelope<Value>, StatusError> {
    let mut nonce = [0u8; 12];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut nonce);
    seal_status_with_nonce(signer, frame, position, now_ms, nonce)
}

/// [`seal_status`] with the nonce given instead of drawn, for fixtures. Replay protection
/// needs [`seal_status`]'s random nonce, never this.
///
/// # Errors
/// As [`seal_status`].
pub fn seal_status_with_nonce(
    signer: &AgentSigner,
    frame: &StatusFrame,
    position: &FeedPosition,
    now_ms: i64,
    nonce: [u8; 12],
) -> Result<AgentEnvelope<Value>, StatusError> {
    let text = encode_status(frame)?;
    let local = signer.identity().peer_id.as_str();
    let sender = AgentId::from_peer_path(&format!("{local}/{STATUS_SENDER_SUFFIX}"))
        .map_err(|_| StatusError::Malformed)?;
    let recipient = AgentId::from_peer_path(&format!("{local}/{STATUS_RECIPIENT_SUFFIX}"))
        .map_err(|_| StatusError::Malformed)?;
    signer
        .sign(
            sender,
            recipient,
            CorrelationId::new(format!("status-{}", frame.op.session())),
            MessageKind::Status,
            String::new(),
            position.next_sequence,
            now_ms.saturating_add(STATUS_FRAME_TTL_MS),
            format!("status-{now_ms}-{}", hex::encode(nonce)),
            position.prev_hash.clone(),
            Value::String(text),
        )
        .map_err(|_| StatusError::Malformed)
}

/// The frame a verified envelope holds, or why it is refused: it must be a status envelope
/// whose body is one string, strictly decoded, and addressed to `local` inside the signature.
///
/// # Errors
/// The refusal the sender is told.
pub fn read_status(
    envelope: &AgentEnvelope<Value>,
    local: &PeerId,
) -> Result<StatusFrame, StatusRefusal> {
    if envelope.header.kind != MessageKind::Status {
        return Err(StatusRefusal::Malformed);
    }
    let text = envelope.body.as_str().ok_or(StatusRefusal::Malformed)?;
    let frame = decode_status(text).map_err(StatusRefusal::from)?;
    if frame.to != *local {
        return Err(StatusRefusal::Malformed);
    }
    Ok(frame)
}

/// What an ingress hands a verified, read status frame to. The door owns every judgment: the
/// ingress has proven only who signed it, that it is paired, and that it is not a replay.
#[async_trait]
pub trait StatusDoor: Send + Sync {
    /// Whether status is on now for anyone. Read afresh for each frame.
    async fn enabled(&self) -> bool;

    /// Judge and apply one frame from the paired peer `from` (the verified signer). The
    /// answer is the whole reply the sender gets.
    async fn handle(&self, from: &PeerId, frame: StatusFrame) -> StatusReply;
}

/// Why a frame has no answer to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusLaneFailure {
    /// The frame was not written: it could not be signed, or the connection failed.
    NotSent,
    /// It was written and nothing readable came back. It may have been taken.
    Unanswered,
}

/// The sender of status frames: signs each into this host's own feed to one paired peer and
/// learns what became of it.
///
/// The feed position toward a peer is the one every sender of frames to it shares
/// ([`FeedLanes`]); the position moves only when the receiver accepted the frame, and a
/// receiver that names a different position is believed once.
pub struct StatusLane {
    signer: AgentSigner,
    transport: Arc<dyn PeerTransport>,
    wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    lanes: Arc<FeedLanes>,
}

impl StatusLane {
    #[must_use]
    pub fn new(
        signer: AgentSigner,
        transport: Arc<dyn PeerTransport>,
        wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
        lanes: Arc<FeedLanes>,
    ) -> Self {
        Self {
            signer,
            transport,
            wall_ms,
            lanes,
        }
    }

    /// Sign and send `op` to `to`, and read the receiver's answer token.
    ///
    /// # Errors
    /// [`StatusLaneFailure`]: nothing was sent, or nothing readable came back.
    pub async fn deliver(
        &self,
        to: &PeerId,
        op: StatusOp,
    ) -> Result<StatusReply, StatusLaneFailure> {
        let frame = StatusFrame { to: to.clone(), op };
        let lane = self.lanes.lane(to);
        let mut position = lane.lock().await;
        let mut corrected = false;
        loop {
            let envelope = seal_status(&self.signer, &frame, &position, (self.wall_ms)())
                .map_err(|_| StatusLaneFailure::NotSent)?;
            let sequence = envelope.header.sequence;
            let hash = entry_hash(&envelope.header).map_err(|_| StatusLaneFailure::NotSent)?;
            let verdict = self
                .transport
                .send_to(to, envelope)
                .await
                .map_err(|_| StatusLaneFailure::NotSent)?;
            if verdict.outcome().is_accepted() {
                *position = FeedPosition::advanced(sequence, hash);
                return verdict
                    .answer()
                    .and_then(StatusReply::parse)
                    .ok_or(StatusLaneFailure::Unanswered);
            }
            match verdict.guided_retry(&position) {
                Some(next) if !corrected => {
                    *position = next;
                    corrected = true;
                }
                _ => return Err(StatusLaneFailure::Unanswered),
            }
        }
    }
}

#[cfg(test)]
#[path = "roster_status_tests.rs"]
mod tests;
