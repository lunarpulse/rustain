//! Daemon ↔ client attach wire protocol (Story 12.2b AC2/AC7).
//!
//! Replaces the 12.1a accept-stub (`lifecycle.rs` drop+log) with a **framed,
//! versioned, bidirectional** protocol over the per-workspace Unix socket. This
//! is the *producer* half: the daemon speaks [`DaemonFrame`], the attach client
//! (Story 12.2c) speaks [`ClientFrame`].
//!
//! ## Framing (zero-Cargo-change, AC7)
//!
//! Each frame is a **`u32` big-endian length prefix + a `serde_json` body**. No
//! `tokio-util` `codec` feature is enabled (it is not a dependency today);
//! [`write_frame`]/[`read_frame`] hand-roll the length-delimiting over any
//! `AsyncRead`/`AsyncWrite`, so they unit-test over an in-memory
//! `tokio::io::duplex` / `UnixStream::pair()` with no real socket. A
//! [`MAX_FRAME_BYTES`] cap bounds the allocation a hostile/garbled length prefix
//! can force.
//!
//! ## `ClientEvent` is the existing `RawEvent` projection — NOT a new one (AC2)
//!
//! [`ClientEvent`] is a **type alias for [`RawEvent`]**
//! (`event_bus.rs::from_app_event`), the project's single serializable projection
//! of `AppEvent`. The daemon's turn forwarder maps each `AppEvent` through that
//! one function and ships the result as [`DaemonFrame::Event`]; the client
//! deserializes the same shape. There is exactly **one** `AppEvent → wire`
//! mapping, in one place — Stories 12.3/12.4 extend `from_app_event`'s coverage
//! there, not here. (`RawEvent` gained `Deserialize` for this in 12.2b; raw
//! `AppEvent` is never serialized — it is `Debug`-only and carries `oneshot`
//! handles.)

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub use super::roster_wire::{InstructOutcome, RosterDetail, RosterOutcome, RosterRequest};
use crate::adapters::rap::AgentSigner;
use crate::domain::models::reasoning::Reasoning;
use crate::domain::models::tool_call::{ApprovalSource, RequestId};
use crate::domain::models::{
    AgentEnvelope, ApprovalOutcome, ChannelKind, ChatMessage, Ed25519Sig, ImageAttachment,
    PeerIdentity, PermissionMode, SemanticMessageType, SendActionId, TeamProposalDecision,
    ToolRisk,
};
use crate::domain::services::pairing::AuthorityTuple;
use crate::infrastructure::runtime::event_bus::RawEvent;

/// Current wire protocol version. Bump on ANY breaking frame-shape change so an
/// older client/daemon is rejected with [`ProtocolError::VersionMismatch`]
/// rather than mis-parsing (forward-compat for 12.3/12.4).
///
/// v10 (2026-10-24, Story 19.21c): attached thread/followup/retract parity and
/// request-keyed shared view streams; reject older clients before proof.
/// v11 (Story 19.21d): TeamSend carries stories; PeerRowControl carries the story summary; an undecodable client frame is answered and skipped
/// v12 (Story 19.24): ShareRecipientStatus; PeerRowControl carries the status preview
/// v13 (Story 19.22): ReplyToRecipientItem carries an optional Accept/Discuss verdict
/// v14 (Story 19.23): TeamSend carries holders_of; PeerRowControl carries the selection line
/// v15 (Story 19.25): ShareRecipientRetro; PeerRowControl carries the retrospective preview
/// v16 (Story 21.2 A4): `ActiveTurn` projects the live terminal-turn generation to the
/// writer; `InterruptTurn` / `InterruptResult` are the attached stop control and its answer
/// v17 (D-106, one additive bump, three stories): Story 22.0c — `AttachSnapshot.transcript`
/// and `History.messages` rows carry a `Timeline` content block (the retained order of a
/// row's reasoning, text and tool calls, as lengths of text the row already carries);
/// Story 22.5 — `AttachSnapshot.effort`, `SetEffort` / `InspectEffort` and `EffortResult`;
/// Story 23.9 — `Steer` and `SteerOutcome`. The version stays exact-match: a v16 peer on
/// either side is refused with `VersionMismatch` before proof, registration or any grant.
/// v18 (Story 26.2, R7): the pairing owner IPC carries the whole authority tuple
/// (`PairProbe`, `EndProof`, `FinishProof` and the new `Ready` name it; `Proved` and the
/// new `Handed` return it). A v17 candidate built before the tuple spoke different shapes
/// on the same version and failed *after* local persistence; the exact-match version makes
/// either combination fail before any affected operation. Local IPC only: no peer wire
/// changes.
/// v19 (Story 26.2, route revision 46=A): the pairing authority moved from the operator
/// roster to the pairing journal. The owner IPC keeps its shapes, but a v18 owner promotes a
/// pairing by writing a roster pin and answers `Proved`, `Handed` and `Ready` from that pin,
/// while this build's owner answers from the journal's union with the roster; two builds on
/// either side of that change would agree on the frame and disagree on who may be paired,
/// admitted or revoked. The exact-match version makes the combination fail at the handshake,
/// before any affected operation. The same version carries the paired-conversation owner
/// requests (Story 26.3: `Converse`, `Observe`, `Submitted`, `Events`), which no earlier build
/// speaks: they ride with the first number that has them. Local IPC only: no peer wire
/// changes.
/// v20 (Story 27.1, slice 3): `SessionsAct` and `SessionsResult`, the writer's controls
/// over messaging between the sessions of one account (the policy for messages from other
/// sessions, the targets this session's agent may write to) and the read of the live
/// sessions. A v19 peer on either side fails at the handshake, before any of it.
/// v21 (Stories 26.10 and 28.1): `SessionsAction::AgentSends` and `SessionsOutcome::AgentSends`,
/// the writer's body-free read of what its own agent sent to paired peers, each send carrying
/// its attempt id; and the writer's shared-room frames `CreateRoom`, `RoomAct`, `GetRoom`,
/// `RoomInvite` and `RoomsSwitch` with their results, with the pushed `RoomInvites` (the
/// writer's cards) and `RoomInviteNotice` (an observer's count). A v20 peer on either side
/// does not know them; the exact-match version makes the combination fail at the handshake.
/// Local IPC only: no peer wire changes.
/// v22 (Story 28.2): `RoomAction` gains `Mediator`, `Share` and `Unshare`, and `Post` carries
/// the members it names and the entry it answers; the room view carries the names, the wake
/// evidence, the mediator, the kind of each post and what the operator shares.
///
/// v23 (Story 28.8): `RoomAction` gains `Appoint`, `Withdraw` and `LeaveForGood`, and `RoomView`
/// the room's `phase`, the `restored` members, the `standing` and `unreachable` members of this
/// host's view, and a co-operator mark on each member. A v21 or v22 peer on either side does not
/// know them; the exact-match version makes the combination fail at the handshake. Local IPC
/// only: no peer wire changes.
///
/// v24 (Story 26.4): `ClientFrame::ShareAct`, `DaemonFrame::ShareResult` and
/// `DaemonFrame::ShareReader`, the writer's controls over guest links and what the reader
/// shows, with their types. A v22 peer on either side does not know them; the exact-match
/// version makes the combination fail at the handshake. Local IPC only: the peer wire gains
/// `MessageKind::Share`, which an older build refuses.
///
/// v25 (Story 28.3): `RoomAction` gains `PostItems`, `Release`, `CloseDiscussion`, `Fetch`,
/// `CancelFetch` and `ReadBody`, and `Mediator` an optional `item`; the answer to `ReadBody`
/// is the new `RoomBody` frame. `RoomView` gains the room's `items` and `contributions`, and
/// each post and each void the `item` it is about. A v23 or v24 peer on either side does not
/// know them; the exact-match version makes the combination fail at the handshake. Local IPC
/// only: no peer wire changes.
///
/// v26 (Story 28.4): `RoomAction` gains `AcceptBundle`, `SendBack`, `DecideConflict` and
/// `DecideDisagreement`, and `RoomView` the room's `conflicts`, `bundles` and `disagreements`
/// and whether this host's agent may decide (`mayDecide`). `RoomRefusal` gains `NotDecider`,
/// `BundleReplaced`, `NothingSelected`, `ReasonEmpty`, `ReasonTooLong`, `DecisionStale` and
/// `OwnWordsInvalid`. A v25 peer on either side does not know them; the exact-match version
/// makes the combination fail at the handshake. Local IPC only: no peer wire changes.
///
/// v28 also carries Story 26.5 (the daemon version 27 of that story is folded into 28 because neither
/// story has shipped): `ClientFrame::Roster`, `DaemonFrame::Roster` and `DaemonFrame::RosterResult`,
/// the daemon's roster of every agent (local children and paired hosts) with the exact targets
/// that need the writer, and the writer's checked acts on them. A v25 or v26 peer on either
/// side does not know them; the exact-match version makes the combination fail at the
/// handshake. Local IPC only: the peer wire gains the status family of its own version.
///
/// v28 (Story 28.5): `ClientFrame::ReviewFallback` and `AnswerFallback`, the
/// creator-writer's review of a waiting host's call and its answer, with the answers
/// `DaemonFrame::FallbackReview` and `FallbackAnswered`, each to the asking connection alone.
/// A v26 peer on either side does not know them; the exact-match version makes the combination
/// fail at the handshake. Local IPC only. The peer wire gains the room profile 7 operations
/// `approval_detail` and `fallback`, which an older build refuses as unknown.
///
/// v29 (Story 28.6): `RoomAction` gains `SetOwnLimit`, `Reopen` and `ReleaseWakeHold`, and
/// `RoomView` the room's `spend` (the spend by dimension, each member's account and state, the
/// accepted work's cost, the stops and the wake holds); `DiscussionView` gains `closedLength`
/// and `closedBudget`. `RoomRefusal` gains `WakeHeld`, `ReopenRefused`, `HoldUnknown`,
/// `NotHoldTarget` and `BudgetStopped`. A v28 peer on either side does not know them; the
/// exact-match version makes the combination fail at the handshake, before any payload is
/// decoded. Local IPC only. The peer wire gains the room profile 8 operations `spend`, `limit`,
/// `limit_reached`, `force_close`, `reopen`, `hold` and `hold_release`, which an older build
/// refuses as unknown.
///
/// v30 (Stories 26.7 and 26.5): `PairAction::VoteTalk`, the words-card answer that means "the
/// words match and my agent and this peer may talk"; `PeerOwnerRequest::ConversationState`;
/// and `ClientFrame::InstructChild` with `DaemonFrame::InstructResult`, the writer's
/// instruction to one running local child and the answer to that connection alone. A v29 peer
/// on either side knows none of them; the exact-match version makes the combination fail at
/// the handshake, so nothing is misread, dropped or taken for a plain yes. Local IPC only.
pub const PROTOCOL_VERSION: u32 = 30;

/// Hard cap on a single frame's JSON body (8 MiB). A length prefix larger than
/// this is rejected before allocation — a garbled or hostile peer cannot force
/// an unbounded `Vec` allocation.
pub const MAX_FRAME_BYTES: u32 = 8 * 1024 * 1024;

/// The serializable projection of `AppEvent` forwarded daemon→client.
///
/// **Reuses [`RawEvent`] wholesale** (see module docs) — one projection, one
/// place. Declared as an alias (not a wrapper) so there is no second type to
/// keep in sync.
pub type ClientEvent = RawEvent;

/// Whether an attachment may submit turns / approvals (writer) or only observe
/// (reader). Multi-attach makes later writers read-only (Story 12.2c); the
/// daemon is the authority — it tags the grant in [`DaemonFrame::AttachAck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttachMode {
    /// May send `UserMessage`/`ApprovalResponse`.
    ReadWrite,
    /// Observe only — write frames are rejected with [`ProtocolError::ReadOnly`].
    ReadOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ConnectionTier {
    #[default]
    TrustedLocal,
    Peer,
}
impl ConnectionTier {
    /// The stable tag bound into an attach-proof transcript. The client signs
    /// over this string and the server verifies against it, so a proof minted
    /// for one tier cannot be replayed (or silently swapped) for another.
    pub const fn proof_tag(self) -> &'static str {
        match self {
            ConnectionTier::TrustedLocal => "trusted-local",
            ConnectionTier::Peer => "peer",
        }
    }
}

/// The initial state the daemon hands a freshly-attached client so it can render
/// the conversation immediately (AC2 `AttachAck.snapshot`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachSnapshot {
    /// The daemon's per-process conversation id.
    pub conversation_id: String,
    /// The current transcript (origin-tagged — AC5). The client may page further
    /// back via [`ClientFrame::HistoryRequest`].
    #[serde(serialize_with = "transcript_serde::serialize")]
    pub transcript: Vec<ChatMessage>,
    /// The daemon's current permission mode (never `Yolo` headless — AC6).
    pub permission_mode: PermissionMode,
    /// Connected channels (honest — AC4 / `StatusSnapshot.channels`).
    pub channels: Vec<ChannelKind>,
    /// Count of tool actions denied-while-unattended and waiting to be resumed
    /// (AC6 #5 — "N actions waiting on you"). The transcript-render of the
    /// individual skipped actions is 12.2c; 12.2b emits the count.
    pub blocked_actions_waiting: usize,
    /// Count of sender-consent cards outstanding and awaiting the designated
    /// writer (F5). Read-only mirrors render this as a passive "N consent
    /// decisions pending" notice; only the ReadWrite writer receives the
    /// actionable card frames.
    #[serde(default)]
    pub pending_consent_cards: usize,
    /// Story 19.20c `O2`: tool approvals retained for the next trusted-local
    /// writer. A read-only mirror prints it as a passive one-line notice; the
    /// writer receives the requests themselves, never this count's card.
    #[serde(default)]
    pub retained_approvals: usize,
    /// Trusted-local row targets only; absent for authenticated Peer tier.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub peer_row_controls:
        std::collections::BTreeMap<String, crate::domain::models::PeerRowControl>,
    #[serde(default, skip_serializing_if = "peer_row_revision_is_zero")]
    pub peer_row_revision: u64,
    /// Process-conversation selection shared by trusted-local attachments only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipient_context_ids: Vec<String>,
    /// Story 19.20c `A6`: transcript tool calls whose arguments this
    /// connection did not receive, and why. Their `input` key is absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld_tool_inputs: Vec<WithheldToolInput>,
    /// Story 22.5: the effort this conversation itself asked for; absent while it
    /// follows the configured default, and always absent for peer attachments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Reasoning>,
}

/// Story 19.20c `A6` — the typed, host-minted reason a projected tool event or
/// transcript tool call carries no arguments. Never a sentinel inside `input`:
/// the projected `input` key is absent on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ToolInputWithheld {
    /// Peer-tier attachments never receive tool arguments (owner ruling O1).
    PeerTier,
    /// The arguments' serialized size does not fit one attach frame.
    TooLarge { bytes: u64 },
}

impl ToolInputWithheld {
    /// The ratified tool-block copy (UX Approval Pattern clarification
    /// 2026-10-20, Observers / Too large rows).
    #[must_use]
    pub fn notice(self) -> String {
        match self {
            Self::PeerTier => "input withheld — not shared with peer attachments".to_owned(),
            Self::TooLarge { bytes } => {
                format!("input too large to show here ({})", human_bytes(bytes))
            }
        }
    }
}

/// Client copy for [`DaemonFrame::FrameTooLarge`] (Story 19.20c `P6`):
/// `<frame> too large to show here (<size>)`, mirroring the ratified
/// tool-input notice.
#[must_use]
pub fn frame_too_large_notice(frame: &str, bytes: u64) -> String {
    format!("{frame} too large to show here ({})", human_bytes(bytes))
}

/// `<n> B` / `<n.n> KiB` / `<n.n> MiB` — sizes for the too-large notice.
#[must_use]
pub fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    #[allow(clippy::cast_precision_loss)]
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{:.1} MiB", value / (KIB * KIB))
    }
}

/// One transcript tool call projected without its arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WithheldToolInput {
    pub message_id: String,
    pub tool_call_id: String,
    pub withheld: ToolInputWithheld,
}

/// Why the daemon refused an [`ClientFrame::ApprovalResponse`] (Story 19.20c
/// `A7`). A refusal resolves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalRefusal {
    /// This connection is not the registered trusted-local writer.
    WriterOnly,
    /// The request is pending but was issued to another connection.
    IssuedElsewhere,
    /// No such pending request: already decided, cancelled, or never issued.
    NoLongerPending,
}

impl std::fmt::Display for ApprovalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::WriterOnly => "approval refused: only the attached writer can decide",
            Self::IssuedElsewhere => "approval refused: that request was issued to another client",
            Self::NoLongerPending => "approval refused: that request is no longer pending",
        })
    }
}

/// Serialize transcript messages with every `null` tool-call `input` key
/// omitted. Lossless: `ToolCallInfo.input` defaults to `null` on decode. A
/// withheld projection therefore carries no placeholder value on the wire.
mod transcript_serde {
    use super::ChatMessage;
    use serde::Serialize as _;

    pub fn serialize<S: serde::Serializer>(
        messages: &[ChatMessage],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(messages).map_err(serde::ser::Error::custom)?;
        if let Some(messages) = value.as_array_mut() {
            for message in messages {
                let calls = message
                    .get_mut("toolCalls")
                    .and_then(serde_json::Value::as_array_mut);
                for call in calls.into_iter().flatten() {
                    super::remove_null_input(call);
                }
            }
        }
        value.serialize(serializer)
    }
}

/// Serialize one projected event with its tool `input` key omitted (the
/// typed [`ToolInputWithheld`] beside it says why).
mod withheld_event_serde {
    use super::RawEvent;
    use serde::Serialize as _;

    pub fn serialize<S: serde::Serializer>(
        event: &RawEvent,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(event).map_err(serde::ser::Error::custom)?;
        for pointer in [
            "/kind/Provider/toolUse",
            "/kind/PeerProvider/toolUse",
            "/kind/Tool/call/request",
        ] {
            if let Some(carrier) = value.pointer_mut(pointer) {
                super::remove_null_input(carrier);
            }
        }
        value.serialize(serializer)
    }
}

fn remove_null_input(carrier: &mut serde_json::Value) {
    if let Some(object) = carrier.as_object_mut() {
        if object.get("input").is_some_and(serde_json::Value::is_null) {
            object.remove("input");
        }
    }
}

fn exact_input_chunk_budget() -> usize {
    // Six bytes per source byte covers `\u00XX`; the remainder is envelope.
    const ENVELOPE_RESERVE: u32 = 64 * 1024;
    (((MAX_FRAME_BYTES - ENVELOPE_RESERVE) / 6) as usize).min(1024 * 1024)
}

/// Story 19.20c `P6`: the one-line summary on the wire is bounded by the same
/// frame-derived budget as one exact-input chunk, ending in `…` when cut — the
/// complete input follows in chunks on the same surface, so it is never lost.
#[must_use]
pub fn bounded_wire_summary(summary: String) -> String {
    let budget = exact_input_chunk_budget();
    if summary.len() <= budget {
        return summary;
    }
    let mut end = budget;
    while !summary.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &summary[..end])
}

/// Story 19.20c `A10` — split the serialized exact input into ordered,
/// UTF-8-safe chunks whose frames stay under [`MAX_FRAME_BYTES`] even at
/// worst-case JSON escaping. Ordinary inputs are one chunk; an empty input is
/// one empty chunk, so every transfer has at least one part.
#[must_use]
pub fn exact_input_chunks(serialized: &str) -> Vec<&str> {
    let budget = exact_input_chunk_budget();
    if serialized.is_empty() {
        return vec![""];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < serialized.len() {
        let mut end = start.saturating_add(budget).min(serialized.len());
        while end > start && !serialized.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = serialized[start..]
                .char_indices()
                .nth(1)
                .map_or(serialized.len(), |(offset, _)| start + offset);
        }
        chunks.push(&serialized[start..end]);
        start = end;
    }
    chunks
}

/// Why a client discarded an exact-input transfer. The request stays
/// decidable; only Review is unavailable (deciding without Review is allowed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExactInputError {
    OutOfOrder { expected: u32, got: u32 },
    Overflow { expected_bytes: u64 },
    CountMismatch { expected: u32, got: u32 },
    LengthMismatch { expected_bytes: u64, got_bytes: u64 },
    Decode(String),
}

/// Story 19.20c `A10` — client-side reassembly of one request's exact input.
/// Review is published only from [`Self::finish`]'s `Ok`: partial, missing,
/// duplicate or out-of-order chunks never appear complete. The caller keys one
/// assembly per `request_id`, so another request's chunks never mix in.
#[derive(Debug)]
pub struct ExactInputAssembly {
    expected_bytes: u64,
    next_sequence: u32,
    buffer: String,
}

impl ExactInputAssembly {
    #[must_use]
    pub fn new(expected_bytes: u64) -> Self {
        Self {
            expected_bytes,
            next_sequence: 0,
            buffer: String::new(),
        }
    }

    /// Append the next chunk; anything but the next sequence is an error.
    pub fn push(&mut self, sequence: u32, data: &str) -> Result<(), ExactInputError> {
        if sequence != self.next_sequence {
            return Err(ExactInputError::OutOfOrder {
                expected: self.next_sequence,
                got: sequence,
            });
        }
        let total = self.buffer.len() as u64 + data.len() as u64;
        if total > self.expected_bytes {
            return Err(ExactInputError::Overflow {
                expected_bytes: self.expected_bytes,
            });
        }
        self.buffer.push_str(data);
        self.next_sequence += 1;
        Ok(())
    }

    /// Validate the completion boundary and decode the exact value.
    pub fn finish(self, chunks: u32) -> Result<serde_json::Value, ExactInputError> {
        if chunks != self.next_sequence {
            return Err(ExactInputError::CountMismatch {
                expected: chunks,
                got: self.next_sequence,
            });
        }
        let got_bytes = self.buffer.len() as u64;
        if got_bytes != self.expected_bytes {
            return Err(ExactInputError::LengthMismatch {
                expected_bytes: self.expected_bytes,
                got_bytes,
            });
        }
        serde_json::from_str(&self.buffer)
            .map_err(|error| ExactInputError::Decode(error.to_string()))
    }
}

fn peer_row_revision_is_zero(revision: &u64) -> bool {
    *revision == 0
}

/// A protocol-level error reported to the peer (and surfaced to the user).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProtocolError {
    /// The client's `protocol_version` does not match the daemon's
    /// [`PROTOCOL_VERSION`]. Carries both so the client can tell the user which
    /// side to upgrade.
    VersionMismatch { daemon: u32, client: u32 },
    /// A write frame (`UserMessage`/`ApprovalResponse`) arrived on a read-only
    /// attachment (AC6 / multi-attach). Daemon-enforced, not client-honor.
    ReadOnly,
    /// The Attach challenge-response proof was absent, malformed, or failed
    /// verification (bad signature, nonce mismatch, identity not bound to its
    /// key, or the transcript's tier/version/read-only did not match the claim).
    /// Reported before any connection registration or mutable side effect.
    AttachProof(String),
    /// The frame could not be decoded (bad JSON / unknown variant).
    Malformed(String),
    /// A peer-mode frame failed signature, identity, TTL, hash, or replay verification.
    PeerVerification(String),
    /// A peer envelope's signed predecessor does not match the sender's
    /// current single-session feed head.
    FeedForkOrGap,
    /// An internal daemon error prevented servicing the request.
    Internal(String),
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtocolError::VersionMismatch { daemon, client } => write!(
                f,
                "attach protocol version mismatch: daemon speaks v{daemon}, client speaks v{client}"
            ),
            ProtocolError::ReadOnly => {
                write!(
                    f,
                    "this attachment is read-only; another client already has write access"
                )
            }
            ProtocolError::Malformed(m) => write!(f, "malformed attach frame: {m}"),
            ProtocolError::PeerVerification(m) => write!(f, "peer frame verification failed: {m}"),
            ProtocolError::FeedForkOrGap => {
                write!(
                    f,
                    "peer frame rejected: signed feed predecessor does not match"
                )
            }
            ProtocolError::AttachProof(m) => {
                write!(f, "attach proof verification failed: {m}")
            }
            ProtocolError::Internal(m) => write!(f, "daemon error: {m}"),
        }
    }
}

/// Opaque token identifying a consolidation proposal generation — the confused-deputy
/// guard (Story 12.2d AC2/AC4, DQ1). Minted by the daemon on generation, carried by the
/// client back in `ConsolidationResolve`. Uniqueness is per-daemon-process via a monotonic
/// counter. Comparable by value — no crypto needed (local Unix socket trust boundary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProposalToken(pub u64);

/// Server-minted identity of one terminal-origin daemon turn (Story 21.2 A4).
/// Projected to the writer in [`DaemonFrame::ActiveTurn`] and echoed back in
/// [`ClientFrame::InterruptTurn`]. It is a stale-target fence only — never an
/// authorization token: the daemon still authorizes the sending connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnGeneration(pub u64);

/// Why an [`ClientFrame::InterruptTurn`] cancelled nothing (Story 21.2 A4).
/// Every refusal leaves every turn, including a newer one, running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterruptRefusal {
    /// This connection is not the registered trusted-local writer.
    NotWriter,
    /// This attachment was granted read-only.
    ReadOnly,
    /// Peer-tier attachments never control the operator's work.
    PeerTier,
    /// No turn is running.
    NoActiveTurn,
    /// The named turn already ended; a different turn may be running.
    Stale,
    /// The named turn was already interrupted and is settling.
    AlreadyInterrupted,
    /// The running turn did not originate at the terminal.
    WrongOrigin,
}

impl std::fmt::Display for InterruptRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotWriter => "stop refused: only the attached writer can stop the turn",
            Self::ReadOnly => "stop refused: this attachment is read-only",
            Self::PeerTier => "stop refused: peer attachments cannot stop the operator's turn",
            Self::NoActiveTurn => "stop refused: no turn is running",
            Self::Stale => "stop refused: that turn already ended",
            Self::AlreadyInterrupted => "stop already requested: the turn is settling",
            Self::WrongOrigin => "stop refused: the running turn did not start at this terminal",
        })
    }
}

/// The daemon's answer to one [`ClientFrame::InterruptTurn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterruptOutcome {
    /// The matching turn's cancellation token was fired. The turn's normal
    /// terminal event follows on the event stream.
    Interrupted,
    /// Nothing was cancelled.
    Refused { reason: InterruptRefusal },
}

/// Story 22.5 — what the daemon knows about the conversation's effort, for an
/// attached client to show. `effective`, `note` and `levels` describe the model the
/// next interactive turn will use and exist only once the daemon has built its turn
/// runtime; an attachment can never cause that build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffortView {
    /// What the next interactive turn asks for.
    pub requested: Reasoning,
    /// `true` when the conversation chose it; `false` when it follows the operator's
    /// configured default.
    pub own: bool,
    /// What that request resolves to for the next turn's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<Reasoning>,
    /// The adjustment, in the words the local panel uses, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The values the model offers (D9), `default` first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<Reasoning>,
    /// `false` when no layer knows the model's tiers and `levels` is a guess.
    #[serde(default)]
    pub known: bool,
}

/// Why the daemon refused a [`ClientFrame::SetEffort`]. A refusal changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EffortRefusal {
    /// This connection is not the registered trusted-local writer.
    NotWriter,
    /// This attachment was granted read-only: it may inspect, never change.
    ReadOnly,
    /// Peer attachments neither read nor change the operator's effort.
    PeerTier,
}

impl std::fmt::Display for EffortRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotWriter => "effort refused: only the attached writer can change it",
            Self::ReadOnly => "effort refused: this attachment is read-only (it can inspect)",
            Self::PeerTier => "effort refused: peer attachments cannot read or change it",
        })
    }
}

/// The daemon's answer to one [`ClientFrame::InspectEffort`] or
/// [`ClientFrame::SetEffort`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EffortOutcome {
    /// The answer to an inspection.
    Current { view: EffortView },
    /// The writer's change was committed to the conversation (and saved); it applies from
    /// the next interactive turn.
    Applied { view: EffortView },
    /// The change is live in the daemon but could not be saved: it applies to the next turn and
    /// is lost if the daemon restarts.
    AppliedUnsaved { view: EffortView },
    /// Nothing changed.
    Refused { reason: EffortRefusal },
}

/// Why a [`ClientFrame::Steer`] was not queued (Story 23.9). Every refusal leaves the live
/// turn, its mailbox and any text already pending untouched, and carries no client bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SteerRefusal {
    /// This connection is not the registered trusted-local writer.
    NotWriter,
    /// This attachment was granted read-only.
    ReadOnly,
    /// Peer attachments never steer the operator's work.
    PeerTier,
    /// No terminal turn is running.
    NoActiveTurn,
    /// The named turn already ended; a different turn may be running.
    Stale,
    /// The running turn was not started by this connection (a predecessor's, or not terminal-origin).
    WrongOrigin,
    /// The text is empty.
    Empty,
    /// The text is over the 32 KiB limit.
    TooLong,
    /// A steering text is already waiting for this turn.
    Occupied,
    /// The turn is being cancelled or settling.
    Closing,
    /// A request number at or below the connection's last: never reused, before or after use.
    DuplicateRequest,
}

impl std::fmt::Display for SteerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotWriter => "Steering refused: only the attached writer can steer",
            Self::ReadOnly => "Steering needs this writable attachment",
            Self::PeerTier => "Steering refused: peer attachments cannot steer the operator's turn",
            Self::NoActiveTurn => "No active turn to steer.",
            Self::Stale => "Steering refused: that turn already ended",
            Self::WrongOrigin => {
                "Steering refused: the running turn did not start at this terminal"
            }
            Self::Empty => "Steering needs some text.",
            Self::TooLong => "Steering text is too long.",
            Self::Occupied => "A steering message is already waiting for this turn.",
            Self::Closing => "This turn can no longer be steered.",
            Self::DuplicateRequest => "Steering refused: that request number was already used",
        })
    }
}

/// The daemon's answers to one [`ClientFrame::Steer`], all to the originating connection
/// alone and never carrying the text: `Queued` or `Refused` at once, then at most one of
/// `Sent` (the text joined an admitted provider request) or `NotSent` (discarded before
/// admission). If the socket breaks first, delivery is unconfirmed, never assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SteerOutcome {
    Queued,
    Sent,
    NotSent,
    Refused { reason: SteerRefusal },
}

/// Human-decided verdict on a received story list, recorded as a reply turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReplyVerdict {
    Accept,
    Discuss,
}

/// Per-item identity for a consolidation proposal — the forward-compat seam for per-item
/// toggle (AI-12.2d-2). Stable within a generation; meaningless across generations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProposalId(pub u32);

/// One consolidation proposal on the wire: a stable per-item [`ProposalId`] paired with
/// its [`MemoryFact`] (Story 12.2d AC2 / Fork-C). 12.2d resolves card-level
/// accept-all/decline-all, but the id is carried NOW so the per-item-toggle fast-follow
/// (AI-12.2d-2) is purely client-side and frame-additive — no wire-frame rework. The id
/// is the addressable handle the toggle will filter on; it never renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposedFact {
    pub id: ProposalId,
    pub fact: crate::domain::models::MemoryFact,
}

/// Trusted-local resolution of a daemon-owned peer response draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerDraftAction {
    Approve,
    Edit { content: String },
    Reject,
    WriteOwn { content: String },
}

/// Client → daemon frames.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientFrame {
    /// First frame after connect — negotiates version + declares whether the
    /// client accepts a read-only grant (multi-attach). MUST precede all others,
    /// and MUST answer the server's [`DaemonFrame::AttachChallenge`] with an
    /// Ed25519 proof of identity possession (Story 17.1a). Required for BOTH
    /// `TrustedLocal` and `Peer` tiers; TrustedLocal then keeps its existing
    /// unsigned application frames, Peer continues to send only `PeerEnvelope`.
    Attach {
        protocol_version: u32,
        read_only_ok: bool,
        #[serde(default)]
        tier: ConnectionTier,
        /// The server-issued challenge nonce this proof answers. Echoed back so
        /// the daemon can bind the proof to the exact challenge it minted (a
        /// proof captured elsewhere cannot satisfy a different connection's nonce).
        challenge_nonce: Vec<u8>,
        /// The identity whose private key produced `proof`. Verified to be
        /// self-consistent (PeerId matches the public key) inside `verify_attach_proof`.
        identity: PeerIdentity,
        /// Ed25519 signature over the domain-separated attach-proof transcript
        /// (nonce, version, tier tag, read-only flag) — supplied by
        /// [`AgentSigner::attach_proof`].
        proof: Ed25519Sig,
    },
    /// Signed peer-mode envelope. Only valid after an Attach with `tier=Peer`.
    PeerEnvelope(Box<AgentEnvelope<serde_json::Value>>),
    /// Submit a user turn (AC3). `images` are fresh attachments for this turn.
    UserMessage {
        text: String,
        images: Vec<ImageAttachment>,
    },
    /// Page conversation history backwards (AC2). `before_index` = the absolute
    /// transcript index to page before (`None` = from the tail); `count` items.
    HistoryRequest {
        before_index: Option<usize>,
        count: usize,
    },
    /// Resolve a forwarded [`DaemonFrame::ApprovalRequest`] (AC6 #1).
    ApprovalResponse {
        request_id: RequestId,
        outcome: ApprovalOutcome,
    },
    /// Answer a `Waiting` MCP-task node's elicitation ticket (17.5b / AC1, D2).
    /// `node` is the task node id (from the room's `TicketAssigned` / node view);
    /// `responses` is the raw `inputResponses` map (`{key: {action, content?}}`),
    /// carried as JSON so the non-`mcp` daemon protocol never depends on the
    /// `mcp`-gated `InputResponse` type. Gated on `AttachMode::ReadWrite`.
    InputResponse {
        node: String,
        responses: serde_json::Value,
    },
    /// Resolve a pending consolidation card — daemon-authoritative (Story 12.2d AC4).
    /// `accept: true` = promote all retained proposals; `false` = decline all.
    /// The token must match the daemon's retained entry (confused-deputy guard).
    ConsolidationResolve { token: ProposalToken, accept: bool },
    ResolvePeerDraft {
        node: String,
        action: PeerDraftAction,
    },
    /// Same-host, append-only retraction of one persisted automatic send.
    /// Only a trusted-local read-write attachment may dispatch it.
    /// `target_seq` is `None` on every normal dispatch: the daemon derives the
    /// journaled disclosure seq itself and merely validates a supplied value.
    RetractAutoResponse {
        message_id: String,
        #[serde(default)]
        target_seq: Option<u64>,
    },
    /// Share one room artifact's signed handle into a Topic with a pinned peer
    /// (Story 18.4a; code-review D3). TrustedLocal + ReadWrite only.
    ///
    /// Routed through the daemon rather than dialed from the CLI because the
    /// daemon is the one process holding both the Topic store and the bound
    /// transport — a CLI-side endpoint would sign with the same identity key
    /// over a second connection and fork the receiver's feed, and its store
    /// would be dropped at exit, so the sender host would never retain its
    /// own log.
    PeerShare {
        /// The alias to share with, as recorded by `peer add`.
        alias: String,
        /// The room artifact whose handle is shared.
        artifact: String,
        /// The Topic to share into (a correlation id).
        topic: String,
        /// A ≤240-byte human summary; `None` derives one from the artifact.
        summary: Option<String>,
    },
    /// Ask the running transport owner to act for a paired peer (Story 26.2,
    /// ADR-26-2-01 §5): probe it, send an ordinary consent-bearing ping through the
    /// owner's own connection, stage its route, or take it back. TrustedLocal, in
    /// **any** mode: it is not a writer operation, takes no lease, and answers no
    /// dialog. An observer's connection may carry it; nothing it can do needs, or
    /// grants, write access.
    PeerOwner { request: PeerOwnerRequest },
    /// The writer's surface over held peer messages (Story 26.3): list what a paired
    /// peer sent that waits for a human, or release or discard exactly one. TrustedLocal,
    /// read-write, **and** the connection that currently holds the writer lease, checked
    /// at dispatch; an observer, a stale lease or another tier is refused and nothing is
    /// released. It never answers a tool permission or a consent card.
    HeldPeerMessages { action: HeldPeerAction },
    /// The writer's controls over messaging between the sessions of one account (Story
    /// 27.1): read the state, set the policy for messages from other sessions, allow or
    /// withdraw one send target. A change needs TrustedLocal, read-write **and** the
    /// connection that holds the writer lease, checked at dispatch and again at the
    /// moment of the change; a read needs TrustedLocal. The daemon resolves every session
    /// the frame names, never the client.
    SessionsAct { action: SessionsAction },
    /// The writer's controls over guest links (Story 26.4): read the state, mint, revoke, open
    /// a pasted link and, once open, say, stop and decide. A change needs TrustedLocal,
    /// read-write **and** the connection that holds the writer lease, checked at dispatch and
    /// again at the moment of the change. Every one is refused `Sharing is off.` until a later
    /// slice serves it.
    ShareAct { action: ShareAction },
    /// An act on one thing of the roster (Story 26.5): open, send, stop or decide it. The
    /// writer's alone: TrustedLocal, read-write **and** the connection holding the writer lease,
    /// checked at dispatch and again at the moment of the effect, with the target and the
    /// version the client saw. Answered by `RosterResult` carrying the same `request`.
    Roster {
        request: u32,
        action: crate::adapters::daemon::roster_wire::RosterRequest,
    },
    /// The writer's instruction to one running local child of this daemon (Story 26.5,
    /// protocol 30). The same gate as every writer act: TrustedLocal, read-write **and** the
    /// connection holding the writer lease, checked at dispatch and again immediately before the
    /// instruction is handed over; a read-only attachment, a peer connection and a connection
    /// that lost the lease are refused and nothing is sent. The daemon resolves the child
    /// itself: only a running, owned, local node of its own registry is instructed, never a
    /// paired peer's node and never one that has settled. `correlation` is the client's key of
    /// this one send, echoed by the answer ([`DaemonFrame::InstructResult`]); a correlation is
    /// handed over at most once.
    InstructChild {
        request: u32,
        correlation: String,
        agent_id: crate::domain::models::AgentId,
        text: crate::adapters::share::PrivateText,
    },
    /// A pairing act on the control centre's writer surface (Story 26.2): read a
    /// pasted link, say *the words match* / *they differ*, or ask where the
    /// pairing stands. TrustedLocal **and** the writer, checked at dispatch on
    /// every frame: an observer, a peer connection or a connection that lost the
    /// lease is refused, so no hidden control can vote.
    Pair { action: PairAction },
    /// The writer creates a shared room bound to this session (Story 28.1, AD-2808): the
    /// room's name, a one-line topic, its budget and the writer's own limit. TrustedLocal,
    /// read-write, **and** the connection that holds the writer lease, checked at dispatch
    /// and again immediately before the room is written; an observer, a stale lease or
    /// another tier is refused and nothing is created. With rooms off it is refused before
    /// any key or file is touched. Answered with [`DaemonFrame::CreateRoomResult`].
    CreateRoom {
        name: String,
        topic: String,
        budget: crate::adapters::shared_room::Budget,
        own_limit: crate::adapters::shared_room::Budget,
    },
    /// The writer acts in the room bound to this session (Story 28.1, AD-2808): post operator
    /// text, change the terms, leave, remove a member, or open a post's details. The same
    /// gate as `CreateRoom`: TrustedLocal, read-write, the connection holding the writer
    /// lease, checked at dispatch and again immediately before the write, with the rooms
    /// switch read live. Answered with [`DaemonFrame::RoomResult`].
    RoomAct {
        action: crate::adapters::shared_room::RoomAction,
    },
    /// Read this session's room (Story 28.1). TrustedLocal only: the writer gets the whole
    /// view, a read-only mirror the same record without the waiting invites, and a Peer
    /// attachment a refusal that says nothing about whether a room exists. Answered with
    /// [`DaemonFrame::RoomResult`].
    GetRoom,
    /// The writer's invites (Story 28.1, AD-2803, AD-2804): which paired agents may be invited,
    /// invite one, the cards of the invites received here, and the answer to one card, bound
    /// to the exact invite hash the card showed. The same gate as `RoomAct`: TrustedLocal,
    /// read-write, the connection holding the writer lease, with the rooms switch read live, and
    /// both asked again immediately before the answer is carried out. Answered with
    /// [`DaemonFrame::RoomInviteResult`].
    RoomInvite {
        action: crate::adapters::shared_room::InviteAction,
    },
    /// The creator's writer asks to see the exact call of one wait of a waiting member's host
    /// (Story 28.5). TrustedLocal, read-write, the connection holding the writer lease, checked
    /// at dispatch and again before the answer is delivered. Answered with
    /// [`DaemonFrame::FallbackReview`] to this connection alone; the call text is never sent to
    /// any other connection and never part of a room view.
    ReviewFallback {
        room: crate::adapters::shared_room::RoomId,
        wait: crate::adapters::shared_room::EntryHash,
    },
    /// The creator's writer answers one wait (Story 28.5): allow once, by the offer the exact
    /// review came with, or deny. Same gate as `ReviewFallback`, asked again immediately before
    /// the answer leaves. Answered with [`DaemonFrame::FallbackAnswered`] only after the waiting
    /// host said it accepted or refused.
    AnswerFallback {
        room: crate::adapters::shared_room::RoomId,
        wait: crate::adapters::shared_room::EntryHash,
        choice: FallbackChoice,
    },
    /// The rooms switch (Story 28.1, AD-2812): any trusted-local connection reads it (the
    /// configuration path is told to the writer only); turning it on or off is the current
    /// read-write writer's alone, with the lease asked again immediately before the user
    /// configuration file is written. Answered with [`DaemonFrame::RoomsSwitchResult`].
    RoomsSwitch {
        action: crate::adapters::shared_room::SwitchAction,
    },
    /// Deliberately acknowledge one recipient-owned durable item.
    /// Trusted-local + read-write; the daemon also enforces the room-content role.
    AcknowledgeRecipientItem { item_id: String },
    /// Deliberately remove one recipient-owned durable item (FR165).
    /// Trusted-local + read-write; the daemon also enforces the room-content role.
    RemoveRecipientItem { item_id: String },
    /// Story 19.18 `AC2(a)` — answer one recipient-owned item with a reply
    /// turn recorded on THIS host (`/team reply`). Trusted-local + read-write
    /// + room-content role, the ack/remove gate. ⛔ Nothing leaves the host:
    /// the asker reads the turn by pulling the thread.
    ReplyToRecipientItem {
        item_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict: Option<ReplyVerdict>,
    },
    /// Record a fixed local defer turn without resolving the pending real answer.
    /// Trusted-local + read-write + room-content role; no reverse delivery.
    DeferRecipientItem { item_id: String },
    /// Share the prepared arrival-time status statement, or canonical nothing.
    /// Trusted-local writer only; never accepts client-supplied status fields.
    ShareRecipientStatus { item_id: String, decline: bool },
    /// Explicit human decision over the daemon's stored retrospective manifest.
    ShareRecipientRetro {
        item_id: String,
        leave_out: Vec<crate::domain::models::RetroField>,
        decline: bool,
    },
    /// Read cached selection/last-use diagnostics without assembly or mutation.
    InspectRecipientContext,
    /// Select/off a daemon-owned received item reference, never a client body.
    SetRecipientContext { item_id: String, selected: bool },
    /// Opt in to the proposal decision surface after a successful attach.
    /// Only a capable TrustedLocal + ReadWrite client may enable publication.
    EnableTeamProposals,
    /// Decide one daemon-owned proposal snapshot. TrustedLocal + ReadWrite only.
    /// Send uses the ordinary send coordinator with `request = proposal`.
    TeamProposalDecision {
        proposal: String,
        decision: TeamProposalDecision,
    },
    /// Story 19.21 `AC4(b)` — one operator `/team send`. `request` is a
    /// client-minted key, unique per connection, echoed by every result and
    /// refusal this command produces. TrustedLocal + ReadWrite only; the
    /// daemon's one send coordinator runs it (never a connection's token).
    TeamSend {
        request: String,
        recipients: Vec<String>,
        text: String,
        #[serde(default)]
        message_type: Option<SemanticMessageType>,
        #[serde(default)]
        subject: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stories: Option<crate::domain::models::StoryManifest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holders_of: Option<crate::domain::models::StorySelector>,
    },
    /// Story 19.21 `AC4(b)` — one `/team board` read. TrustedLocal; a
    /// read-only attachment may ask. ⛔ Never pushed: it is an explicit read.
    TeamBoard {
        request: String,
        selector: TeamBoardRequest,
    },
    /// Story 19.21c: trusted-local thread read, including read-only attachments.
    TeamThread {
        request: String,
        peer: String,
        item_id: String,
    },
    /// Story 19.21c: a writer's single-recipient linked human followup.
    TeamFollowup {
        request: String,
        peer: String,
        reply_to: String,
        text: String,
    },
    /// Story 19.21c: writer-only preview; the target stays daemon-owned.
    TeamRetractPreview {
        request: String,
        peer: String,
        item_id: String,
    },
    /// Story 19.21c: compare-and-take the origin connection's preview.
    TeamRetractDecision { request: String, confirm: bool },
    /// Story 19.21 `AC4(b)` — `/team status`, computed
    /// daemon-side over the daemon's composed roster and consent projection.
    /// TrustedLocal; a read-only attachment may ask.
    TeamStatus { request: String },
    /// Story 19.21 `AC4(d)` — `/team untrust <alias>`: revoke the standing
    /// sender consent durably through the daemon's consent path.
    /// TrustedLocal + ReadWrite only.
    RevokeSenderConsent { request: String, alias: String },
    /// Story 21.2 A4 — stop the running terminal-origin turn named by
    /// `generation`. Answered reader-side with [`DaemonFrame::InterruptResult`],
    /// never queued behind the operator FIFO. Only the current trusted-local
    /// read-write writer can cancel anything.
    InterruptTurn { generation: TurnGeneration },
    /// Story 22.5 — read the conversation's effort. Answered in the reader with
    /// [`DaemonFrame::EffortResult`] to this connection only; any trusted-local
    /// attachment may ask, read-only included. Never builds the turn runtime.
    InspectEffort { request: u32 },
    /// Story 23.9 — add `text` to the running terminal turn at its next provider request.
    /// `generation` names the turn (a stale-target fence); authority is the daemon's: the
    /// connection must be the live trusted-local writer that STARTED that turn. `request`
    /// must exceed every request number this connection used. Answered in the reader,
    /// outside the operator FIFO, with [`DaemonFrame::SteerOutcome`].
    Steer {
        request: u32,
        generation: TurnGeneration,
        text: String,
    },
    /// Story 22.5 — change the conversation's effort. The registered trusted-local
    /// read-write writer only; it rides the operator FIFO so it orders with that
    /// writer's own messages. The writer commits on the acknowledgement
    /// ([`EffortOutcome::Applied`]), never before.
    SetEffort { request: u32, effort: Reasoning },
    /// Detach cleanly (the turn continues daemon-side — AC4).
    Detach,
}

/// A sender-local proposal lifecycle result, never a recipient delivery outcome.
#[non_exhaustive]
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TeamProposalCloseOutcome {
    Dismissed,
    Withdrawn,
    Refused { reason: String },
}

/// Which board a [`ClientFrame::TeamBoard`] asks for (Story 19.21 `AC3(a)`).
/// The wire twin of the TUI's `TeamBoardSelector`; the two convert in the
/// client and in the bridge, so the daemon never names a TUI type.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TeamBoardRequest {
    Inventory,
    Peer(String),
    Last,
    Action(String),
    Actions,
}

/// Story 19.21c: feature-independent rendered preview; never carries a task.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TeamRetractPreviewView {
    Card {
        peer: String,
        item_id: String,
        body: String,
        armed: bool,
    },
    Answer {
        message: String,
    },
}

/// Why a recipient's send did not complete, with its provenance (Story 19.21
/// `AC1(d)`): a ratified local sentence versus text a peer influenced.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TeamSendCauseKind {
    Ratified,
    PeerInfluenced,
}

/// A typed send-failure cause on the wire — never a pre-rendered row.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamSendCause {
    pub kind: TeamSendCauseKind,
    pub text: String,
}

/// The wire serialization shape for one feature-independent domain
/// `RecipientOutcome`; the client re-renders it through the shared row renderer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TeamSendOutcome {
    Delivered,
    Declined,
    AwaitingApproval,
    AcceptedWithoutItem,
    AskedQuestion {
        task_id: String,
    },
    Unreachable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<TeamSendCause>,
    },
    NoUsableAnswer,
    NotSent,
}

impl From<&crate::domain::models::RecipientOutcome> for TeamSendOutcome {
    fn from(outcome: &crate::domain::models::RecipientOutcome) -> Self {
        use crate::domain::models::{RecipientOutcome as Outcome, SendCause};
        match outcome {
            Outcome::Delivered => Self::Delivered,
            Outcome::Declined => Self::Declined,
            Outcome::AwaitingApproval => Self::AwaitingApproval,
            Outcome::AcceptedWithoutItem => Self::AcceptedWithoutItem,
            Outcome::AskedQuestion { task_id } => Self::AskedQuestion {
                task_id: task_id.clone(),
            },
            Outcome::Unreachable { cause } => Self::Unreachable {
                cause: cause.as_ref().map(|cause| TeamSendCause {
                    kind: match cause {
                        SendCause::Ratified(_) => TeamSendCauseKind::Ratified,
                        SendCause::PeerInfluenced(_) => TeamSendCauseKind::PeerInfluenced,
                    },
                    text: cause.as_str().to_owned(),
                }),
            },
            Outcome::NoUsableAnswer => Self::NoUsableAnswer,
            Outcome::NotSent => Self::NotSent,
        }
    }
}

impl From<TeamSendOutcome> for crate::domain::models::RecipientOutcome {
    fn from(outcome: TeamSendOutcome) -> Self {
        use crate::domain::models::SendCause;
        match outcome {
            TeamSendOutcome::Delivered => Self::Delivered,
            TeamSendOutcome::Declined => Self::Declined,
            TeamSendOutcome::AwaitingApproval => Self::AwaitingApproval,
            TeamSendOutcome::AcceptedWithoutItem => Self::AcceptedWithoutItem,
            TeamSendOutcome::AskedQuestion { task_id } => Self::AskedQuestion { task_id },
            TeamSendOutcome::Unreachable { cause } => Self::Unreachable {
                cause: cause.map(|cause| match cause.kind {
                    TeamSendCauseKind::Ratified => SendCause::Ratified(cause.text),
                    TeamSendCauseKind::PeerInfluenced => SendCause::PeerInfluenced(cause.text),
                }),
            },
            TeamSendOutcome::NoUsableAnswer => Self::NoUsableAnswer,
            TeamSendOutcome::NotSent => Self::NotSent,
        }
    }
}

/// A pasted pair link on its way to the daemon. It is a bearer secret: its
/// `Debug` shows nothing, so no log line, panic message or test failure can carry
/// it, and the daemon hands it to the pairing reader once and keeps nothing.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PairSecret(String);

impl PairSecret {
    /// Wrap a pasted token.
    #[must_use]
    pub fn new(token: String) -> Self {
        Self(token)
    }

    /// The text, for the one reader.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for PairSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PairSecret(********)")
    }
}

/// What a writer surface may do to the pairing of its host (Story 26.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PairAction {
    /// Read this link and start presenting it.
    Open { link: PairSecret },
    /// `true`: the words match. `false`: they differ (requests cancellation). A
    /// `true` names the one-use decision token of the comparison it answers; a frame
    /// without a matching token authorizes nothing.
    Vote {
        yes: bool,
        #[serde(default)]
        decision: u64,
    },
    /// *The words match, and let my agent and this peer talk*: a `Vote { yes: true }` that is
    /// also the writer's explicit conversation consent (the `t` key of the words card),
    /// recorded in this ceremony's own pairing record. Names the comparison like any yes. The
    /// one way to give the consent; a daemon of an older protocol cannot decode it, which is
    /// why the protocol version moved to 30.
    VoteTalk {
        #[serde(default)]
        decision: u64,
    },
    /// Report the current state again (a surface that just attached or resumed).
    Sync,
}

/// What a CLI process may ask the transport owner to do (Story 26.2). Every
/// request names a peer by the operator's alias (or, for a removal, by the
/// identity the pin had); the owner resolves everything else from the files on
/// disk, so nothing here can name a path, an address or a relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerOwnerRequest {
    /// A content-free liveness probe: no message, no consent, no model.
    Probe { alias: String },
    /// The ordinary `peer ping` frame, sent through the owner's transport. It
    /// carries real message semantics and still needs the receiver's consent.
    Ping {
        alias: String,
        /// Frames on one connection (the owner bounds it).
        count: u32,
        /// Milliseconds between frames (the owner bounds it).
        interval_ms: u64,
    },
    /// Persisted route to live route: stage `alias`'s route in the running owner.
    StageRoute { alias: String },
    /// Drop the route and any warm connection of a peer whose pin was removed.
    RemoveRoute { peer: String },
    /// Probe the peer of a **probe-only** pairing grant (RR-262-32/34). The owner
    /// reads the grant from the pairing journal (never from the roster or the saved
    /// routes), stages a live route from it, probes, and answers [`PeerOwnerOutcome::Proved`]
    /// only for a reply that verified against that key over that grant's relay. The
    /// caller names the grant's `peer` and `generation`; a request that does not
    /// match the stored grant is refused.
    PairProbe {
        /// The authority tuple the caller holds.
        tuple: AuthorityTuple,
    },
    /// End the **proof lease** of `tuple` (its probe-only grant ended without being
    /// promoted), pinned or not. A proof lease is never an ordinary route; this never
    /// touches one, nor another ceremony's lease, and a late end for another tuple is a
    /// no-op.
    EndProof {
        /// The tuple whose lease ends.
        tuple: AuthorityTuple,
    },
    /// The handoff of a **promoted** pairing: install the ordinary route of exactly
    /// `tuple` in the running transport (the roster lock is held from the durable joined
    /// snapshot through the installation and the ownership transfer), then end that
    /// tuple's proof lease. Answers `Handed` for the same tuple only when it is live; a
    /// pairing that was replaced or revoked first is refused, never acknowledged.
    FinishProof {
        /// The tuple handed off.
        tuple: AuthorityTuple,
    },
    /// Whether the owner holds the ordinary route of exactly `tuple` right now: the
    /// query that tells a lost acknowledgement from a refusal. `Handed` if so,
    /// `Refused` if the owner has no such route.
    Ready {
        /// The tuple asked about.
        tuple: AuthorityTuple,
    },
    /// Record the operator's conversation consent for the **pending** grant of `ceremony`
    /// whose peer endpoint key is `peer` (both hex), in the daemon's tool-protected
    /// conversation directory, before the local yes is sent. `Done`: it is recorded. `Refused`:
    /// it is not, and why (no such pending grant, or a directory a tool could write). The
    /// daemon checks both against the journal; nothing here names a path.
    RecordConsent { ceremony: String, peer: String },
    /// Whether this daemon will let `peer`'s conversation messages through, asked once a
    /// pairing that carries the operator's consent stands, so the receipt says only what is
    /// true. `Done`: it will. `Rendered { failed: false }`: it will, with the condition in the
    /// text. `Rendered { failed: true }`: it will not, and the text says why (the profile turns
    /// conversation off or refuses the peer, the daemon needs a restart). Brings nothing up and
    /// changes nothing.
    ConversationState {
        /// The peer (its peer id) whose consent was just recorded.
        peer: String,
    },
    /// One paired-conversation message (Story 26.3). The text rides this local
    /// socket to the owner and nowhere else; every answer about it is body-free.
    Converse {
        alias: String,
        mode: crate::domain::models::conversation_delivery::DeliveryMode,
        intent: ConverseIntent,
        /// A thread of the operator's naming for an ask or plain text.
        thread: Option<String>,
        body: RedactedText,
    },
    /// Follow one attempt: body-free events after `after`, waiting up to
    /// `wait_ms` for news.
    Observe {
        attempt: String,
        after: u32,
        wait_ms: u64,
    },
}

/// What the writer asks of the held peer messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HeldPeerAction {
    List,
    /// Read one peer's conversation (Story 26.3): what that peer sent, held or not, and
    /// the asks still waiting for this side's reply. The same writer gate as a decision:
    /// held text is the writer's to read.
    Thread {
        alias: String,
        /// Where the reader's view stands; `None` reads a reset snapshot. A cursor that is
        /// foreign, from another session or no longer retained is answered with a reset or
        /// a refusal, never with a gap.
        cursor: Option<crate::domain::models::conversation_delivery::Cursor>,
    },
    /// Release or discard one message at the version the decision was prepared
    /// against; a message that changed since, or that is another item which later took
    /// the same id, or that belongs to another session incarnation, is refused, never
    /// decided.
    Decide {
        peer: String,
        message: String,
        /// The receiving session this card came from.
        incarnation: crate::domain::models::conversation_delivery::SessionIncarnation,
        /// A version the receiver issues once and never again.
        generation: u64,
        release: bool,
    },
    /// The writer's own reply to the newest ask the local session whose display ID is
    /// `session` put to this one; its text is the writer's, sent through the local link.
    Reply {
        session: String,
        /// The ask's ID when the session has several open; `None` names its only one.
        message: Option<String>,
        body: RedactedText,
    },
}

/// What a local session's held message carries beside the paired fields; a paired peer's has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldSession {
    pub intent: String,
    pub mode: crate::domain::models::conversation_delivery::DeliveryMode,
    pub waits_ms: u64,
}

/// One message waiting for the writer; its text is the peer's own, shown only inside a
/// delimited body under `label`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldPeerItem {
    pub peer: String,
    pub alias: String,
    pub thread: String,
    pub message: String,
    /// The receiving session this card belongs to; a decision is judged against it.
    pub incarnation: crate::domain::models::conversation_delivery::SessionIncarnation,
    /// A version the receiver issues once and never again (not a per-item counter).
    pub generation: u64,
    pub reason: String,
    pub label: String,
    pub body: RedactedText,
    pub session: Option<HeldSession>,
}

impl std::fmt::Debug for HeldPeerItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldPeerItem")
            .field("alias", &self.alias)
            .field("message", &self.message)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// The answer to a [`ClientFrame::CreateRoom`]: the room that now exists, or the one reason
/// none was made. A refusal carries no text the writer typed and no path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CreateRoomOutcome {
    Created {
        view: Box<crate::adapters::shared_room::RoomView>,
    },
    Refused {
        reason: crate::adapters::shared_room::RoomRefusal,
    },
}

/// The answer to a [`ClientFrame::RoomAct`] or a [`ClientFrame::GetRoom`]: the room as it is
/// now, or the one reason nothing was done. A refusal carries no text the writer typed and no
/// path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoomOutcome {
    View {
        view: Box<crate::adapters::shared_room::RoomView>,
    },
    Refused {
        reason: crate::adapters::shared_room::RoomRefusal,
    },
}

/// The answer to a [`ClientFrame::RoomInvite`]. A refusal carries no text of any invite and no
/// path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InviteOutcome {
    /// The paired agents that may be invited: alias only, no operator name.
    Invitable {
        peers: Vec<crate::adapters::shared_room::PairedPeer>,
    },
    /// The invite was sent; the room as it is now, with the pending row.
    Invited {
        invite: crate::adapters::shared_room::EntryHash,
        view: Box<crate::adapters::shared_room::RoomView>,
    },
    /// The received invites.
    Cards {
        cards: Vec<crate::adapters::shared_room::InviteCard>,
    },
    /// The answer was carried out; `state` is where the invite stands, and the cards are as
    /// they are now.
    Answered {
        state: crate::adapters::shared_room::ReceivedState,
        cards: Vec<crate::adapters::shared_room::InviteCard>,
    },
    Refused {
        reason: crate::adapters::shared_room::RoomRefusal,
    },
}

/// What the creator's writer answers to a waiting call (Story 28.5). No always-allow value
/// exists to be sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FallbackChoice {
    /// Allow this one call, by the offer the review came with.
    AllowOnce {
        decision: GuestDecisionRef,
    },
    Deny,
}

/// The answer to a [`ClientFrame::ReviewFallback`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FallbackReviewOutcome {
    /// The whole call, and the offer an allow must carry.
    Exact {
        text: crate::adapters::share::PrivateText,
        decision: GuestDecisionRef,
    },
    /// The call exists and cannot be shown whole here, so it cannot be allowed from here.
    Unavailable,
    Refused {
        reason: crate::adapters::shared_room::FallbackRefusal,
    },
}

/// The answer to a [`ClientFrame::AnswerFallback`]: what the waiting host confirmed, or why not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FallbackAnswerOutcome {
    /// The waiting host accepted the answer.
    Applied {
        outcome: crate::adapters::shared_room::FallbackOutcome,
    },
    /// Nothing happened, or nothing is known to have: the reason in classes.
    Refused {
        reason: crate::adapters::shared_room::FallbackRefusal,
    },
}

/// The answer to a [`ClientFrame::RoomsSwitch`]: the switch as it now stands, or the one
/// reason it was not changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SwitchOutcome {
    Switch {
        switch: crate::adapters::shared_room::RoomsSwitch,
    },
    Refused {
        reason: crate::adapters::shared_room::SwitchRefusal,
    },
}

/// The answer to a [`ClientFrame::HeldPeerMessages`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HeldPeerOutcome {
    Items {
        items: Vec<HeldPeerItem>,
    },
    /// One peer's conversation as the receiving mailbox holds it now: a reset snapshot
    /// of that peer's items (every read is a reset, so no event is missed or counted
    /// twice) and the asks waiting for this side.
    Thread {
        alias: String,
        /// The label of this host's own agent in `<host> agent` turns.
        host: String,
        watch: crate::domain::models::conversation_delivery::WatchResult,
        open_asks: Vec<(
            crate::domain::models::conversation_delivery::AskHandle,
            crate::domain::models::conversation_delivery::AskAddressee,
        )>,
    },
    Released,
    Discarded,
    /// The reply was handed to the local link; nothing is claimed about delivery.
    Replied,
    /// Nothing was decided; the sentence says why.
    Refused {
        reason: String,
    },
}

/// What a message from another session of this account does here. The default is hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionAccept {
    /// Queue it without a manual release.
    Allow,
    /// Park it for the writer.
    Hold,
    /// Refuse it, and everything of that kind that is not yet confirmed.
    Refuse,
}

/// What the writer asks of messaging between sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionsAction {
    /// Read the state.
    Status,
    /// Set the policy for messages from other sessions.
    Policy { accept: SessionAccept },
    /// Let this session's agent write to one live session. `selector` is the full
    /// selector or a unique prefix of one live now; the daemon resolves it.
    AllowSend { selector: String },
    /// Take that permission back.
    WithdrawSend { selector: String },
    /// Read what became of this session's own recent sends, for the writer's notices. Only
    /// the current writer is answered.
    Sends,
    /// Read what this session's agent sent to paired peers and what became of each, for the
    /// writer's Stage line and notices. Only the current writer is answered.
    AgentSends,
}

/// What the writer asks of guest links (Story 26.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareAction {
    /// Read the state: whether sharing is on, the grants, the open reader.
    Status,
    /// Turn sharing on or off in the operator's own settings.
    Enable(bool),
    /// Mint a link for `role`; `dialogs` only with `Control`. `audience` picks one paired host
    /// by alias when several are eligible.
    Mint {
        role: crate::adapters::share::Role,
        dialogs: bool,
        audience: Option<String>,
    },
    /// End one link, by the id the list shows.
    Revoke { link_id: String },
    /// Open a pasted link: the daemon parses it, the text never reaches the composer.
    Open {
        link: crate::adapters::share::LinkText,
    },
    /// Resume the open reader after a break.
    Resume,
    /// Retry a first load that failed.
    Retry,
    /// Close the open reader.
    Close,
    /// Say something to the watched agent, through the paired conversation.
    Send {
        text: crate::adapters::share::PrivateText,
        mode: crate::domain::models::conversation_delivery::DeliveryMode,
        /// The reader's number of this Say: every later word about it carries it, so a
        /// receipt of an earlier Say is never shown as the last one's.
        say: u32,
    },
    /// Stop the turn the reader observed, and only that one.
    Stop { turn: u64 },
    /// Answer one offered dialog.
    Decide {
        decision: GuestDecisionRef,
        outcome: crate::adapters::share::Decision,
    },
}

/// Names one offered dialog: the request and the offer made for this holder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestDecisionRef {
    pub request_id: String,
    pub offer_id: String,
}

/// Where one grant stands, as its issuer lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GrantState {
    /// Minted, not claimed.
    Waiting,
    /// Claimed, its holder connected.
    Active,
    /// Claimed, its holder not connected now.
    Disconnected,
}

/// One grant in the issuer's list: never the link or any secret of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantRow {
    /// The first eight characters of the link id.
    pub link_id: String,
    pub role: crate::adapters::share::Role,
    pub dialogs: bool,
    /// The paired host's alias as the roster has it now.
    pub audience: String,
    pub state: GrantState,
    pub age_ms: u64,
}

/// The answer to a [`ShareAction`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareOutcome {
    /// Refused, with the sentence to show.
    Refused {
        reason: String,
    },
    Status {
        enabled: bool,
        /// The roles this host mints and serves; empty until a slice turns one on.
        roles: Vec<crate::adapters::share::Role>,
        grants: Vec<GrantRow>,
        /// Where this client's own reader stands, when one is open.
        reader: Option<ReaderState>,
    },
    /// A link was minted. The only time its text is sent; it is shown once.
    Minted {
        link: crate::adapters::share::LinkText,
        grant: GrantRow,
    },
    Revoked {
        link_id: String,
    },
    /// Accepted: the effect shows as reader events.
    Done,
}

/// Where the reader's first load or connection stands, in words the reader shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReaderState {
    /// Waiting for the first answer.
    Connecting {
        waited_ms: u64,
    },
    /// The first load, with how many bytes of it have arrived.
    Loading {
        received: u64,
    },
    Live,
    /// The connection broke; the reader keeps what it has and tries again. Never `Ended`.
    Disconnected,
    /// The first load failed, with its cause in words; `Retry` asks again.
    Failed {
        cause: String,
    },
    /// The issuer ended the grant: the old link opens nothing.
    Ended {
        why: crate::adapters::share::EndReason,
    },
}

/// One row of the watched session as a guest may read it: prose and tool identity, never a
/// tool input or result text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderRow {
    /// Stable within the watched session.
    pub id: String,
    /// `user`, `agent` or `peer`.
    pub speaker: String,
    pub text: String,
    pub tool: Option<ReaderTool>,
}

/// A tool the agent used: its name and whether it failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderTool {
    pub name: String,
    pub is_error: bool,
}

/// One ordinary dialog offered to this reader, with the exact call shown to it alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderOffer {
    pub decision: GuestDecisionRef,
    pub kind: crate::adapters::share::OfferKind,
    pub text: crate::adapters::share::PrivateText,
    pub choices: Vec<crate::adapters::share::OfferChoice>,
}

/// What the writer's reader shows next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReaderEvent {
    State(ReaderState),
    /// Rows to show. `reset`: discard what is shown first (a new first load, or a reset inside
    /// the same session). `omitted_before`: older rows the bound left out.
    Rows {
        reset: bool,
        omitted_before: bool,
        rows: Vec<ReaderRow>,
    },
    /// Decisions waiting on the host, by kind, and nothing else about them.
    Counts {
        ordinary: u16,
        elevated: u16,
        consent: u16,
    },
    Offer(ReaderOffer),
    /// An offer is over (decided anywhere, expired, or the grant lost it).
    OfferClosed {
        decision: GuestDecisionRef,
    },
    /// The issuer took this reader's answer to an offer and acted on it. Sent only after the
    /// issuer said so, never when the answer was merely sent; the card's `OfferClosed` follows.
    Decided {
        decision: GuestDecisionRef,
        outcome: crate::adapters::share::Decision,
    },
    /// What this link grants, from the issuer's answer to the claim or the resume: sent before
    /// the rows, so the reader shows what it may do and never guesses.
    Granted {
        role: crate::adapters::share::Role,
        dialogs: bool,
    },
    /// The turn the watched agent is running now, or `None` when it is idle. A stop names
    /// exactly this value, so a stale confirmation stops nothing.
    Turn {
        generation: Option<u64>,
    },
    /// What became of this reader's own Say, in the receipt's words.
    Said {
        say: u32,
        words: String,
        state: SendState,
    },
    /// A Say or a Stop of this reader did not happen, and why: nothing was sent, or nothing
    /// came back that proves it was.
    NotDone {
        act: ReaderAct,
        reason: String,
    },
}

/// Which act of the reader a [`ReaderEvent::NotDone`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReaderAct {
    /// The Say with this number.
    Say(u32),
    Stop,
    /// An answer to an offered dialog.
    Decide,
}

/// One message this session's agent sent to a paired peer, body-free: no text, no thread,
/// no key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSendNote {
    /// The sender-side attempt, stable for the send's life: a display tells sends apart by
    /// it, never by alias (a revoked peer's alias changes) or message ID.
    pub attempt: String,
    /// The peer's alias as the roster has it now; `(peer)` when it is no longer known.
    pub peer: String,
    pub message: String,
    /// `a note`, `a question` or `a reply`.
    pub kind: String,
    pub mode: crate::domain::models::conversation_delivery::DeliveryMode,
    pub state: SendState,
    /// The last receipt in fixed words.
    pub words: String,
    /// How long ago it was sent, in milliseconds.
    pub age_ms: u64,
}

/// Where one message this session's agent sent has got to, from the last receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SendState {
    /// No verdict yet.
    Pending,
    Queued,
    Admitted,
    Held,
    Refused,
    /// Refused because its time ran out.
    Expired,
    NotSent,
    Unknown,
    Answered,
}

/// One message this session's agent sent to another session, body-free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendNote {
    /// The first characters of the target's ID, as its label shows them.
    pub target: String,
    pub message: String,
    /// `a note`, `a question` or `a reply`.
    pub kind: String,
    pub state: SendState,
    /// The last receipt in fixed words.
    pub words: String,
    /// When a wake limit parked it: the limit, its scope and its window in words.
    pub limit: Option<String>,
}

/// How this session's recent sends stand, as numbers only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendCounts {
    pub total: u32,
    pub held: u32,
    pub refused: u32,
    pub unknown: u32,
    pub answered: u32,
}

/// One send target the writer allowed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedTarget {
    /// The incarnation that was allowed, as the live listing names it.
    pub selector: String,
    /// Whether that incarnation is live now. A replaced session is not: the permission
    /// names one incarnation and its successor has none.
    pub live: bool,
}

/// One live session of this account, as the listing shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRow {
    pub selector: String,
    /// `idle` or `busy`.
    pub state: String,
    /// This session's own row.
    pub own: bool,
    /// Whether this session's agent may write to it.
    pub allowed: bool,
}

/// The answer to a [`ClientFrame::SessionsAct`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionsOutcome {
    /// The state after the act (or as it stands, for a read).
    State {
        policy: SessionAccept,
        targets: Vec<AllowedTarget>,
        sessions: Vec<SessionRow>,
        /// This session's own selector; `None` while it is not listed.
        own: Option<String>,
        /// A sentence when the list of sessions or of targets is not the whole truth.
        incomplete: Option<String>,
        /// This session's recent sends with their last receipt: the current writer's alone.
        sends: Vec<SendNote>,
        /// The same, as counts: all a read-only trusted-local attachment gets.
        send_counts: SendCounts,
    },
    /// The answer to [`SessionsAction::Sends`]. `live` is false when there is nothing to
    /// follow (messaging is off, or the asker is not the writer): the asker stops asking.
    Sends { live: bool, sends: Vec<SendNote> },
    /// The answer to [`SessionsAction::AgentSends`]. `live` is false when the asker is not
    /// the current writer or no paired link is bound: the asker stops asking.
    AgentSends {
        live: bool,
        sends: Vec<AgentSendNote>,
    },
    /// Nothing changed; the sentence says why.
    Refused { reason: String },
}

/// What a conversation message is, as the operator typed it. A reply names its
/// ask by `thread/message`; the owner finds the full handle in its own mailbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConverseIntent {
    Text,
    Ask(crate::domain::models::conversation_delivery::AskAddressee),
    Reply { thread: String, message: String },
}

/// Message text on the local socket. Its `Debug` says how long it is and nothing
/// else, so no log of a request can carry a message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RedactedText(String);

impl RedactedText {
    #[must_use]
    pub fn new(text: String) -> Self {
        Self(text)
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for RedactedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} bytes of message text>", self.0.len())
    }
}

/// The answer to a [`ClientFrame::PeerOwner`].
///
/// `Rendered` carries the operator text exactly as the CLI prints it, so the
/// words are the same whichever process did the work. `Refused` is a refusal made
/// **before** anything was sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerOwnerOutcome {
    /// What happened, as text, and whether it is a failure.
    Rendered { text: String, failed: bool },
    /// The route step finished.
    Done,
    /// Nothing was sent; `reason` is the operator-ready line.
    Refused { reason: String },
    /// A [`PeerOwnerRequest::PairProbe`] was answered by the granted key over the
    /// granted relay: what was proved, for the grant it was made for.
    #[serde(rename_all = "camelCase")]
    Proved {
        /// The tuple the probe was made for (the evidence is a candidate for its route
        /// revision, not proof that revision is committed).
        tuple: Box<AuthorityTuple>,
        /// The canonical relay URL observed for this exchange (an observation, not proof of every byte).
        relay: String,
        /// The measured round trip, in milliseconds.
        rtt_ms: u64,
    },
    /// The owner could not observe what was asked (a busy control slot, an unreadable
    /// file, a failed barrier): neither held nor refused.
    Unknown { reason: String },
    /// The handoff of exactly this tuple is done (or, for `Ready`, the owner holds it).
    Handed {
        /// The tuple acknowledged.
        tuple: Box<AuthorityTuple>,
    },
    /// A conversation message was handed to the conversation link (Story 26.3).
    /// Ids only; this says nothing about delivery.
    Submitted {
        attempt: String,
        thread: String,
        message: String,
    },
    /// Body-free events of one conversation attempt.
    Events {
        observation: crate::adapters::rap::Observation,
    },
}

/// The outcome of a [`ClientFrame::PeerShare`] (Story 18.4a).
///
/// ⛔ `Advertised` says the handle was advertised, ⛔ never that the peer took
/// it, agreed with it, or read it: topic gossip is fire-and-forget and nothing
/// answered. `Refused` carries the operator-ready reason; every refusal arm
/// says what was **not** done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerShareOutcome {
    /// The signed handle was written to the peer and recorded locally.
    Advertised,
    /// Nothing was shared; `reason` is the operator-ready line.
    Refused { reason: String },
}

/// The operator action whose exact result is correlated to a recipient target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipientAction {
    Reply,
    Defer,
    ShareStatus,
    ShareRetro,
    Acknowledge,
    Response,
    ContextSelect,
    ContextRemove,
    /// Story 19.21 `AC4(b)`: the operator `/team` commands whose request-keyed
    /// refusals travel on this envelope ([`RecipientActionTarget::Request`]).
    TeamSend,
    TeamBoard,
    /// Story 19.21c: request-keyed thread and retract refusals.
    TeamThread,
    TeamRetract,
    TeamStatus,
    RevokeSenderConsent,
}

/// The exact item or peer-response node named by an operator action.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RecipientActionTarget {
    Item {
        item_id: String,
    },
    Node {
        node_id: String,
    },
    /// One client-minted `/team` request key (Story 19.21 `AC4(b)`), scoped by
    /// the originating connection. Never an item or node id.
    Request {
        request: String,
    },
}

/// Authoritative result of one deliberate action; context is process-local.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipientActionOutcome {
    /// The action was durably applied. An answer turn, when one was recorded,
    /// is identified by its receipt; a valid no-turn action has no receipt.
    Applied {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<RecipientReplyReceipt>,
    },
    /// The requested state already held; no new durable record was appended.
    Idempotent,
    /// A process-conversation reference was selected/removed, or already held.
    ContextSelection { selected: bool, changed: bool },
    /// No action was applied.
    Refused { error: ProtocolError },
}

/// Receipt for a reply turn durably appended by the action.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipientReplyReceipt {
    pub item_id: String,
    pub turn_id: String,
    #[serde(
        default,
        skip_serializing_if = "crate::domain::models::ReplyKind::is_answer"
    )]
    pub kind: crate::domain::models::ReplyKind,
}

/// Daemon → client frames.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DaemonFrame {
    /// Server-first: a fresh, one-use challenge nonce. Sent immediately on
    /// connect; the client MUST echo it back (bound into its proof) in the
    /// answering [`ClientFrame::Attach`]. A proof minted for any other nonce
    /// fails verification, so a captured attach cannot be replayed on a new
    /// connection (which receives its own fresh nonce).
    AttachChallenge { nonce: Vec<u8> },
    /// Accept an attach: the granted mode + the initial render snapshot.
    AttachAck {
        granted_mode: AttachMode,
        snapshot: AttachSnapshot,
    },
    /// A forwarded turn event (the reused [`ClientEvent`]/`RawEvent` projection).
    Event(ClientEvent),
    /// Story 19.20c `A6` — a tool event projected for this connection without
    /// its arguments: the event's tool `input` key is absent and `withheld`
    /// says why (Peer tier, or too large for one frame).
    ToolEventWithheld {
        #[serde(serialize_with = "withheld_event_serde::serialize")]
        event: ClientEvent,
        withheld: ToolInputWithheld,
    },
    /// Story 19.20c `P6` — a frame that would exceed [`MAX_FRAME_BYTES`] even
    /// after projection. Sent instead of that frame; the connection stays up.
    FrameTooLarge { frame: String, bytes: u64 },
    /// Committed local transcript/control mutation, trusted-local observers only.
    PeerRowOperation(
        #[serde(with = "peer_row_operation_serde")]
        std::sync::Arc<crate::domain::models::PeerRowOperation>,
    ),
    /// A page of history in response to [`ClientFrame::HistoryRequest`].
    History {
        #[serde(serialize_with = "transcript_serde::serialize")]
        messages: Vec<ChatMessage>,
        has_more: bool,
        /// Story 19.20c `A6`: tool calls on this page without their arguments.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        withheld_tool_inputs: Vec<WithheldToolInput>,
    },
    /// A decision is needed — sent to the registered writer only. The writer
    /// renders the card and replies [`ClientFrame::ApprovalResponse`].
    ///
    /// Story 19.20c: for a tool approval `summary` is the one-line per-tool
    /// summary (writer-only, so it may contain values) and `input_bytes` is the
    /// serialized size of the exact input that follows as ordered
    /// [`DaemonFrame::ApprovalInputChunk`]s and one
    /// [`DaemonFrame::ApprovalInputComplete`]. For a sender-consent card
    /// (`tool == "a2a/sender-consent"`) `summary` is the unchanged card text
    /// and `input_bytes` is `None`.
    ApprovalRequest {
        request_id: RequestId,
        tool: String,
        source: ApprovalSource,
        risk: ToolRisk,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_bytes: Option<u64>,
    },
    /// One ordered UTF-8-safe part of a tool approval's serialized exact input.
    ApprovalInputChunk {
        request_id: RequestId,
        sequence: u32,
        data: String,
    },
    /// Completion boundary for a request's exact input: `chunks` parts sent.
    ApprovalInputComplete { request_id: RequestId, chunks: u32 },
    /// Story 19.20c `A7` — an `ApprovalResponse` was refused; nothing resolved.
    ApprovalRefused {
        request_id: RequestId,
        reason: ApprovalRefusal,
    },
    /// Story 19.20c `AC6` — the request issued to this writer was resolved or
    /// cancelled; the client retires its card, queue entry, Review and any
    /// partial transfer. Late chunks for it are ignored.
    ApprovalClosed { request_id: RequestId },
    /// Consolidation proposals generated by the daemon — sent to the writer only
    /// (Story 12.2d AC2). The client renders the existing `PendingConsolidationCard`
    /// verbatim and sends `ConsolidationResolve` on accept/decline.
    ConsolidationProposed {
        token: ProposalToken,
        proposals: Vec<ProposedFact>,
    },
    /// Peer envelope was verified and accepted by the daemon wire boundary.
    PeerAccepted { sequence: u64 },
    /// The outcome of a [`ClientFrame::PeerShare`] (Story 18.4a).
    PeerShareResult { outcome: PeerShareOutcome },
    /// The answer to a [`ClientFrame::PeerOwner`] (Story 26.2).
    PeerOwnerResult { outcome: PeerOwnerOutcome },
    /// The answer to a [`ClientFrame::HeldPeerMessages`], to its connection alone.
    HeldPeerMessages { outcome: HeldPeerOutcome },
    /// The answer to a [`ClientFrame::CreateRoom`], to its connection alone.
    CreateRoomResult { outcome: CreateRoomOutcome },
    /// The answer to a [`ClientFrame::RoomAct`] or [`ClientFrame::GetRoom`], to its connection
    /// alone.
    RoomResult { outcome: RoomOutcome },
    /// The answer to a `RoomAct` that asked to read a body: the verified body as text, at most
    /// 64 KiB, and whether it was cut. A refusal is a `RoomResult`.
    RoomBody {
        contribution: crate::adapters::shared_room::EntryHash,
        text: String,
        truncated: bool,
    },
    /// The answer to a [`ClientFrame::RoomInvite`], to its connection alone.
    RoomInviteResult { outcome: InviteOutcome },
    /// The answer to a [`ClientFrame::RoomsSwitch`], to its connection alone.
    RoomsSwitchResult { outcome: SwitchOutcome },
    /// The answer to a [`ClientFrame::ReviewFallback`], to its connection alone: the private
    /// text of a call goes nowhere else.
    FallbackReview {
        room: crate::adapters::shared_room::RoomId,
        wait: crate::adapters::shared_room::EntryHash,
        outcome: FallbackReviewOutcome,
    },
    /// The answer to a [`ClientFrame::AnswerFallback`], to its connection alone.
    FallbackAnswered {
        room: crate::adapters::shared_room::RoomId,
        wait: crate::adapters::shared_room::EntryHash,
        outcome: FallbackAnswerOutcome,
    },
    /// Pushed to the writer when an invite arrives, is voided, expires or is confirmed: the
    /// cards as they stand.
    RoomInvites {
        cards: Vec<crate::adapters::shared_room::InviteCard>,
    },
    /// Pushed to a read-only mirror: how many invites wait for the writer's decision, nothing
    /// else. A peer attachment is sent neither.
    RoomInviteNotice { waiting: usize },
    /// Pushed to the writer: a sentence this host tells its own operator and no other member
    /// (a body too large to post). Never part of the record.
    RoomNotice { text: String },
    /// The answer to a [`ClientFrame::SessionsAct`], to its connection alone.
    SessionsResult { outcome: SessionsOutcome },
    /// The answer to a [`ClientFrame::ShareAct`], to its connection alone.
    ShareResult { outcome: ShareOutcome },
    /// The roster as this attachment may see it (Story 26.5): rows and targets for the
    /// writer, the tally alone for a read-only mirror, nothing for a peer. A whole
    /// replacement, empty included, never a patch.
    Roster {
        view: crate::domain::models::roster::RosterView,
    },
    /// The answer to a [`ClientFrame::Roster`], to its connection alone.
    RosterResult {
        request: u32,
        outcome: crate::adapters::daemon::roster_wire::RosterOutcome,
    },
    /// The answer to a [`ClientFrame::InstructChild`], to its connection alone.
    InstructResult {
        request: u32,
        correlation: String,
        outcome: crate::adapters::daemon::roster_wire::InstructOutcome,
    },
    /// Pushed to the writer that opened a link: what its reader shows next. Never to a mirror
    /// or a peer attachment.
    ShareReader { event: ReaderEvent },
    /// Where this host's pairing stands, for the writer (Story 26.2): the words, the
    /// countdown, the outcome. `None`: nothing is pending. Never carries the link.
    PairState {
        view: Option<crate::domain::models::PairView>,
    },
    /// What an observer may know: whether a pairing waits for the writer. No
    /// words, no peer name, no relay.
    PairNotice { waiting: bool },
    /// Correlated result of a deliberate recipient action. Every request is answered
    /// with its exact action and target, including refusals and idempotent no-ops.
    RecipientActionResult {
        action: RecipientAction,
        target: RecipientActionTarget,
        outcome: RecipientActionOutcome,
    },
    /// Cached context inventory and shared selection state; trusted-local only.
    RecipientContextState {
        selected_item_ids: Vec<String>,
        inventory: String,
        /// Inventory is foreground Info only in response to explicit inspection.
        #[serde(default)]
        show_inventory: bool,
    },
    /// Exact sender-local snapshot, addressed only to the trusted writer.
    TeamProposal {
        proposal: String,
        recipients: Vec<String>,
        message_type: SemanticMessageType,
        body: String,
    },
    /// Dismissal, withdrawal or correlated refusal. Not a send settlement.
    TeamProposalClosed {
        proposal: String,
        outcome: TeamProposalCloseOutcome,
    },
    /// Story 19.21 `AC4(b)` — the send action was durably recorded; `request`
    /// binds the client's stable block to the sender-local action id.
    /// Origin connection only. ⛔ Never sent when the record failed.
    TeamSendStarted {
        request: String,
        action: SendActionId,
        /// Resolved aliases only for `--holders-of`; absent on earlier sends.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        recipients: Vec<String>,
    },
    /// One recipient's durable typed settlement, to the originating connection
    /// only. A request settles each index at most once.
    TeamSendSettled {
        request: String,
        index: usize,
        outcome: TeamSendOutcome,
    },
    /// Story 19.21c: bounded ordered fragment of a board, thread or retract view.
    TeamViewChunk {
        request: String,
        sequence: u32,
        view: String,
    },
    /// Explicit boundary for a complete request-correlated rendered view.
    TeamViewDone { request: String, chunks: u32 },
    /// Story 19.21c: private preview for the originating writer only.
    TeamRetractPreviewed {
        request: String,
        preview: TeamRetractPreviewView,
    },
    /// Story 19.21c: terminal retract sentence, after any remembered board.
    TeamRetractAnswered { request: String, message: String },
    /// The rendered `/team status` answer.
    TeamStatusResult { request: String, message: String },
    /// The durable answer to [`ClientFrame::RevokeSenderConsent`].
    SenderConsentRevoked {
        request: String,
        alias: String,
        message: String,
    },
    /// Story 21.2 A4 — the live terminal-origin turn's generation, sent to the
    /// trusted-local writer when a turn starts, on attach during an active turn,
    /// and as `None` when that turn ends.
    ActiveTurn { generation: Option<TurnGeneration> },
    /// Story 21.2 A4 — the honest answer to one [`ClientFrame::InterruptTurn`].
    InterruptResult {
        generation: TurnGeneration,
        outcome: InterruptOutcome,
    },
    /// Story 22.5 — the answer to one [`ClientFrame::InspectEffort`] or
    /// [`ClientFrame::SetEffort`], to the asking connection only.
    EffortResult {
        request: u32,
        outcome: EffortOutcome,
    },
    /// Story 23.9 — the honest answer to one [`ClientFrame::Steer`], to its connection only.
    SteerOutcome { request: u32, outcome: SteerOutcome },
    /// Acknowledge a clean [`ClientFrame::Detach`].
    Detached,
    /// A protocol-level error (e.g. version mismatch, read-only write attempt).
    Error(ProtocolError),
}

mod peer_row_operation_serde {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        operation: &std::sync::Arc<crate::domain::models::PeerRowOperation>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        operation.as_ref().serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<std::sync::Arc<crate::domain::models::PeerRowOperation>, D::Error> {
        crate::domain::models::PeerRowOperation::deserialize(deserializer).map(std::sync::Arc::new)
    }
}

/// Errors from the framing layer.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame too large: {0} bytes exceeds the {1}-byte cap")]
    TooLarge(u32, u32),
    #[error("truncated frame: peer disconnected mid-header")]
    Truncated,
    #[error("malformed frame: {0}")]
    Malformed(String),
}

/// Write one length-delimited JSON frame. `u32` big-endian length prefix + body,
/// then flush. Rejects an over-cap body before writing.
///
/// The prefix and body are assembled in one buffer and emitted by a single
/// `write_all`, so a short write continues the same buffer and a failure leaves
/// the caller one decision: retire the connection. Never retry a failed frame
/// from zero on the same half — its prefix may already be on the wire.
pub async fn write_frame<W, F>(w: &mut W, frame: &F) -> Result<(), FrameError>
where
    W: AsyncWriteExt + Unpin,
    F: Serialize,
{
    let mut buf = vec![0u8; 4];
    serde_json::to_writer(&mut buf, frame)?;
    let len = buf.len() - 4;
    if len > MAX_FRAME_BYTES as usize {
        return Err(FrameError::TooLarge(len as u32, MAX_FRAME_BYTES));
    }
    buf[..4].copy_from_slice(&(len as u32).to_be_bytes());
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

/// Resumable decoder for length-delimited JSON frames.
///
/// A bare [`read_frame`] future owns its progress: dropping it (for example when
/// another `select!` branch wins) discards bytes already consumed and the next
/// read would take a body byte for a length prefix. `FrameReader` keeps that
/// progress in the struct, so [`FrameReader::read`] is cancel-safe: it may lose a
/// `select!` race at any await point and the next call resumes at the same byte.
///
/// It never reads past the end of the current frame, so a one-shot caller can
/// hand the stream to another reader afterwards. A framing error (zero length,
/// over-cap length) is sticky: later calls repeat it without consuming more
/// bytes. An undecodable JSON body is consumed whole and the next call starts at
/// the next frame.
#[derive(Debug, Default)]
pub struct FrameReader {
    header: [u8; 4],
    header_filled: usize,
    body: Option<Vec<u8>>,
    body_filled: usize,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the next frame. `Ok(None)` is a clean EOF at a frame boundary.
    ///
    /// Cancel-safe: every await is a single `AsyncRead::read` whose result is
    /// recorded before the next await.
    pub async fn read<R, F>(&mut self, r: &mut R) -> Result<Option<F>, FrameError>
    where
        R: AsyncReadExt + Unpin,
        F: DeserializeOwned,
    {
        loop {
            if self.body.is_none() {
                if self.header_filled < self.header.len() {
                    let n = r
                        .read(&mut self.header[self.header_filled..])
                        .await
                        .map_err(FrameError::Io)?;
                    if n == 0 {
                        if self.header_filled == 0 {
                            return Ok(None); // clean EOF at frame boundary
                        }
                        return Err(FrameError::Io(std::io::ErrorKind::UnexpectedEof.into()));
                    }
                    self.header_filled += n;
                    continue;
                }
                let len = u32::from_be_bytes(self.header);
                if len == 0 {
                    return Err(FrameError::Malformed("zero-length frame".into()));
                }
                if len > MAX_FRAME_BYTES {
                    return Err(FrameError::TooLarge(len, MAX_FRAME_BYTES));
                }
                self.body = Some(vec![0u8; len as usize]);
                self.body_filled = 0;
            }
            let body = self.body.as_mut().expect("body allocated above");
            if self.body_filled < body.len() {
                let n = r.read(&mut body[self.body_filled..]).await?;
                if n == 0 {
                    return Err(FrameError::Io(std::io::ErrorKind::UnexpectedEof.into()));
                }
                self.body_filled += n;
                continue;
            }
            let body = self.body.take().expect("body complete");
            self.header_filled = 0;
            self.body_filled = 0;
            return Ok(Some(serde_json::from_slice(&body)?));
        }
    }
}

/// Read one length-delimited JSON frame.
///
/// Returns `Ok(None)` on a **clean** EOF at a frame boundary (the peer closed the
/// connection) so a read loop can `while let Some(frame) = read_frame(..)?`.
/// Rejects an over-cap length prefix before allocating.
///
/// **Not cancel-safe**: dropping the future loses consumed bytes. Use it only
/// where nothing can win a race against it; a `select!` branch must hold a
/// [`FrameReader`] outside the loop instead.
pub async fn read_frame<R, F>(r: &mut R) -> Result<Option<F>, FrameError>
where
    R: AsyncReadExt + Unpin,
    F: DeserializeOwned,
{
    FrameReader::new().read(r).await
}

/// Client-side challenge-response for the attach handshake.
///
/// Reads the daemon's one-use [`DaemonFrame::AttachChallenge`], builds an
/// Ed25519 proof over it with `signer`, and writes the proof-bearing
/// [`ClientFrame::Attach`]. The proof binds the signer's identity to the server
/// nonce, the negotiated [`PROTOCOL_VERSION`], `tier`'s [`proof_tag`](ConnectionTier::proof_tag),
/// and `read_only_ok`, so it cannot be replayed across nonces, tiers, versions,
/// or read-only grants.
///
/// Returns once the `Attach` is written; the caller reads the `AttachAck` (or
/// `Error`) separately. Generic over `AsyncRead`/`AsyncWrite` so it runs over a
/// `UnixStream::pair()` in tests with no disk or wall clock.
pub async fn answer_attach_challenge<R, W>(
    read_half: &mut R,
    write_half: &mut W,
    read_only_ok: bool,
    tier: ConnectionTier,
    signer: &AgentSigner,
) -> Result<(), FrameError>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let nonce = match read_frame::<_, DaemonFrame>(read_half).await? {
        Some(DaemonFrame::AttachChallenge { nonce }) => nonce,
        Some(other) => {
            return Err(FrameError::Malformed(format!(
                "expected AttachChallenge from daemon, got {other:?}"
            )));
        }
        None => {
            return Err(FrameError::Malformed(
                "daemon closed the connection before issuing a challenge".into(),
            ));
        }
    };
    let proof = signer.attach_proof(&nonce, PROTOCOL_VERSION, tier.proof_tag(), read_only_ok);
    write_frame(
        write_half,
        &ClientFrame::Attach {
            protocol_version: PROTOCOL_VERSION,
            read_only_ok,
            tier,
            challenge_nonce: nonce,
            identity: signer.identity().clone(),
            proof,
        },
    )
    .await
}

/// Test sink for the write side: accepts at most `chunk` bytes per `poll_write`
/// and, once `fail_after` bytes were accepted, fails every write.
#[cfg(test)]
pub(crate) mod test_sink {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;

    pub(crate) struct ShortSink {
        pub(crate) bytes: Vec<u8>,
        pub(crate) chunk: usize,
        pub(crate) fail_after: Option<usize>,
        pub(crate) calls_after_failure: usize,
        failed: bool,
    }

    impl ShortSink {
        pub(crate) fn new(chunk: usize, fail_after: Option<usize>) -> Self {
            Self {
                bytes: Vec::new(),
                chunk,
                fail_after,
                calls_after_failure: 0,
                failed: false,
            }
        }
    }

    impl AsyncWrite for ShortSink {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = &mut *self;
            if this.failed {
                this.calls_after_failure += 1;
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            let room = this
                .fail_after
                .map_or(usize::MAX, |limit| limit - this.bytes.len());
            if room == 0 {
                this.failed = true;
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            let n = buf.len().min(this.chunk).min(room);
            this.bytes.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{NoticeLevel, StreamChunk};
    use crate::infrastructure::runtime::event_bus::RawEventKind;

    #[test]
    fn the_share_frames_of_protocol_24_round_trip_without_a_secret() {
        use crate::adapters::share::{LinkId, LinkSecret, LinkText, Role, ShareLink};
        let peer = crate::domain::models::PeerId::from_public_key(&[8; 32]).unwrap();
        let link = ShareLink::new(
            peer,
            LinkId::from_bytes([1; 16]),
            LinkSecret::from_bytes([2; 32]),
        );
        let actions = vec![
            ShareAction::Status,
            ShareAction::Enable(true),
            ShareAction::Mint {
                role: Role::Control,
                dialogs: true,
                audience: Some("hq".into()),
            },
            ShareAction::Open {
                link: LinkText::new(&link),
            },
            ShareAction::Stop { turn: 3 },
        ];
        for action in actions {
            let frame = ClientFrame::ShareAct { action };
            let text = serde_json::to_string(&frame).unwrap();
            let back = serde_json::from_str::<ClientFrame>(&text).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), text);
            assert!(!format!("{frame:?}").contains(&link.encode()));
        }
        let results = [
            DaemonFrame::ShareResult {
                outcome: ShareOutcome::Refused {
                    reason: crate::adapters::share::SHARING_OFF.into(),
                },
            },
            DaemonFrame::ShareReader {
                event: ReaderEvent::State(ReaderState::Connecting { waited_ms: 5 }),
            },
        ];
        for frame in results {
            let text = serde_json::to_string(&frame).unwrap();
            let back = serde_json::from_str::<DaemonFrame>(&text).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), text);
        }
    }

    #[test]
    fn story19_22_reply_verdict_field_is_optional_and_round_trips() {
        let legacy = serde_json::json!({"replyToRecipientItem":{"item_id":"ri-story","text":"plain answer"}});
        let frame: ClientFrame = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(
            &frame,
            ClientFrame::ReplyToRecipientItem { verdict: None, .. }
        ));
        assert_eq!(serde_json::to_value(frame).unwrap(), legacy);
        for (token, expected) in [
            ("accept", ReplyVerdict::Accept),
            ("discuss", ReplyVerdict::Discuss),
        ] {
            let mut wire = legacy.clone();
            wire["replyToRecipientItem"]["verdict"] = serde_json::json!(token);
            let frame: ClientFrame = serde_json::from_value(wire.clone()).unwrap();
            assert!(
                matches!(
                    &frame,
                    ClientFrame::ReplyToRecipientItem {
                        verdict: Some(actual),
                        ..
                    } if *actual == expected
                ),
                "{token}"
            );
            assert_eq!(serde_json::to_value(frame).unwrap(), wire);
        }
    }

    /// A well-formed PeerIdentity for wire round-trip fixtures (correctness of
    /// the proof itself is exercised by the daemon/server tests, not here).
    fn sample_identity() -> PeerIdentity {
        PeerIdentity::from_public_key(vec![1u8; 32]).expect("32-byte key is a valid identity")
    }

    fn sample_proof() -> Ed25519Sig {
        Ed25519Sig(vec![0u8; 64])
    }

    /// Story 19.20c `A10`/`M26`/`M27`: every chunk frame fits the cap at
    /// worst-case escaping, chunks split only on char boundaries, and the
    /// assembly reproduces the exact value byte for byte.
    #[test]
    fn exact_input_chunks_fit_the_cap_and_reassemble_exactly() {
        let content = format!("{}\"\\\n漢🙂{}", "\u{1}".repeat(3_000_000), "TAIL");
        let input = serde_json::json!({ "file_path": "/w/big", "content": content });
        let serialized = serde_json::to_string(&input).unwrap();
        let chunks = exact_input_chunks(&serialized);
        assert!(chunks.len() > 1, "a large input travels in several parts");
        let id = RequestId("r-big".into());
        let mut assembly = ExactInputAssembly::new(serialized.len() as u64);
        for (sequence, data) in chunks.iter().enumerate() {
            let frame = DaemonFrame::ApprovalInputChunk {
                request_id: id.clone(),
                sequence: sequence as u32,
                data: (*data).to_owned(),
            };
            let bytes = serde_json::to_vec(&frame).unwrap();
            assert!(bytes.len() < MAX_FRAME_BYTES as usize, "{}", bytes.len());
            assembly.push(sequence as u32, data).unwrap();
        }
        assert_eq!(assembly.finish(chunks.len() as u32).unwrap(), input);
        assert_eq!(exact_input_chunks(""), [""]);
    }

    #[test]
    fn huge_single_line_summary_fits_frame_without_losing_exact_input() {
        let input =
            serde_json::json!({ "command": format!("{}漢🙂TAIL", "x".repeat(10 * 1024 * 1024)) });
        let serialized = serde_json::to_string(&input).unwrap();
        let summary = bounded_wire_summary(
            crate::domain::services::approval_presentation::summary("Bash", &input, true),
        );
        assert!(summary.ends_with('…'));
        let frame = DaemonFrame::ApprovalRequest {
            request_id: RequestId("r-huge-summary".into()),
            tool: "Bash".into(),
            source: ApprovalSource::ForegroundTurn {
                conversation_id: "c".into(),
            },
            risk: ToolRisk::Elevated,
            summary,
            input_bytes: Some(serialized.len() as u64),
        };
        assert!(serde_json::to_vec(&frame).unwrap().len() < MAX_FRAME_BYTES as usize);
        let chunks = exact_input_chunks(&serialized);
        let mut assembly = ExactInputAssembly::new(serialized.len() as u64);
        for (sequence, data) in chunks.iter().enumerate() {
            assembly.push(sequence as u32, data).unwrap();
        }
        assert_eq!(assembly.finish(chunks.len() as u32).unwrap(), input);
        assert_eq!(bounded_wire_summary("short".into()), "short");
        let unicode = bounded_wire_summary("漢🙂".repeat(1024 * 1024));
        assert!(unicode.ends_with('…'));
    }

    /// Partial, duplicate, out-of-order or miscounted transfers never complete.
    #[test]
    fn exact_input_assembly_rejects_incomplete_or_misordered_parts() {
        let serialized = r#"{"command":"ls"}"#;
        let (head, tail) = serialized.split_at(5);
        let mut assembly = ExactInputAssembly::new(serialized.len() as u64);
        assert!(matches!(
            assembly.push(1, tail),
            Err(ExactInputError::OutOfOrder {
                expected: 0,
                got: 1
            })
        ));
        assembly.push(0, head).unwrap();
        assert!(assembly.push(0, head).is_err(), "duplicate part");
        let partial = ExactInputAssembly::new(serialized.len() as u64);
        assert!(partial.finish(0).is_err(), "missing parts");
        let mut short = ExactInputAssembly::new(serialized.len() as u64);
        short.push(0, head).unwrap();
        assert!(matches!(
            short.finish(1),
            Err(ExactInputError::LengthMismatch { .. })
        ));
        let mut over = ExactInputAssembly::new(3);
        assert!(matches!(
            over.push(0, serialized),
            Err(ExactInputError::Overflow { .. })
        ));
        assembly.push(1, tail).unwrap();
        assert!(matches!(
            assembly.finish(3),
            Err(ExactInputError::CountMismatch { .. })
        ));
    }

    /// `A6`: a withheld projection carries no `input` key on the wire — not a
    /// placeholder — and the typed reason travels beside it.
    #[test]
    fn withheld_projections_omit_the_input_key() {
        let frame = DaemonFrame::ToolEventWithheld {
            event: RawEvent {
                conversation_id: None,
                timestamp_ms: 1,
                kind: RawEventKind::Tool(crate::domain::models::ToolCallTransition {
                    conversation_id: "c".into(),
                    call: crate::domain::models::ToolCall::Scheduled {
                        id: "t-1".into(),
                        request: crate::domain::models::ToolCallRequest {
                            id: "t-1".into(),
                            tool_name: "Bash".into(),
                            input: serde_json::Value::Null,
                        },
                    },
                }),
            },
            withheld: ToolInputWithheld::PeerTier,
        };
        let wire = serde_json::to_value(&frame).unwrap();
        let request = wire
            .pointer("/toolEventWithheld/event/kind/Tool/call/request")
            .expect("request present");
        assert!(request.get("input").is_none(), "{wire}");
        assert_eq!(
            wire.pointer("/toolEventWithheld/withheld/kind"),
            Some(&serde_json::json!("peerTier"))
        );
        let decoded: DaemonFrame = serde_json::from_value(wire).unwrap();
        assert!(matches!(
            decoded,
            DaemonFrame::ToolEventWithheld {
                withheld: ToolInputWithheld::PeerTier,
                ..
            }
        ));
    }

    fn sample_client_frames() -> Vec<ClientFrame> {
        vec![
            ClientFrame::Attach {
                protocol_version: PROTOCOL_VERSION,
                read_only_ok: true,
                tier: ConnectionTier::TrustedLocal,
                challenge_nonce: b"server-challenge-nonce".to_vec(),
                identity: sample_identity(),
                proof: sample_proof(),
            },
            ClientFrame::UserMessage {
                text: "hello".into(),
                images: vec![],
            },
            ClientFrame::HistoryRequest {
                before_index: Some(10),
                count: 50,
            },
            ClientFrame::ApprovalResponse {
                request_id: RequestId::new(),
                outcome: ApprovalOutcome::Once,
            },
            ClientFrame::DeferRecipientItem {
                item_id: "ri-1".into(),
            },
            ClientFrame::ShareRecipientStatus {
                item_id: "ri-1".into(),
                decline: false,
            },
            ClientFrame::ShareRecipientStatus {
                item_id: "ri-1".into(),
                decline: true,
            },
            ClientFrame::ShareRecipientRetro {
                item_id: "ri-1".into(),
                leave_out: vec![crate::domain::models::RetroField::ReplyTimes],
                decline: false,
            },
            ClientFrame::ShareRecipientRetro {
                item_id: "ri-1".into(),
                leave_out: vec![],
                decline: true,
            },
            ClientFrame::EnableTeamProposals,
            ClientFrame::TeamProposalDecision {
                proposal: "tp_send".into(),
                decision: TeamProposalDecision::Send,
            },
            ClientFrame::TeamProposalDecision {
                proposal: "tp_dismiss".into(),
                decision: TeamProposalDecision::Dismiss,
            },
            ClientFrame::TeamSend {
                request: "send-1".into(),
                recipients: vec!["alice".into()],
                text: "hello from daemon".into(),
                message_type: Some(SemanticMessageType::StoryAssignment),
                subject: Some("sprint-7".into()),
                stories: None,
                holders_of: None,
            },
            ClientFrame::TeamBoard {
                request: "board-inventory".into(),
                selector: TeamBoardRequest::Inventory,
            },
            ClientFrame::TeamBoard {
                request: "board-peer".into(),
                selector: TeamBoardRequest::Peer("alice".into()),
            },
            ClientFrame::TeamBoard {
                request: "board-last".into(),
                selector: TeamBoardRequest::Last,
            },
            ClientFrame::TeamBoard {
                request: "board-action".into(),
                selector: TeamBoardRequest::Action("sa_action".into()),
            },
            ClientFrame::TeamBoard {
                request: "board-actions".into(),
                selector: TeamBoardRequest::Actions,
            },
            ClientFrame::TeamThread {
                request: "thread-1".into(),
                peer: "alice".into(),
                item_id: "ri_a".into(),
            },
            ClientFrame::TeamFollowup {
                request: "followup-1".into(),
                peer: "alice".into(),
                reply_to: "turn-1".into(),
                text: "more".into(),
            },
            ClientFrame::TeamRetractPreview {
                request: "retract-1".into(),
                peer: "alice".into(),
                item_id: "ri_a".into(),
            },
            ClientFrame::TeamRetractDecision {
                request: "retract-1".into(),
                confirm: true,
            },
            ClientFrame::TeamRetractDecision {
                request: "retract-2".into(),
                confirm: false,
            },
            ClientFrame::TeamStatus {
                request: "status-1".into(),
            },
            ClientFrame::RevokeSenderConsent {
                request: "untrust-1".into(),
                alias: "alice".into(),
            },
            ClientFrame::InterruptTurn {
                generation: TurnGeneration(7),
            },
            ClientFrame::InspectEffort { request: 4 },
            ClientFrame::Steer {
                request: 8,
                generation: TurnGeneration(7),
                text: "use the other file".into(),
            },
            ClientFrame::SetEffort {
                request: 5,
                effort: Reasoning::Off,
            },
            ClientFrame::InstructChild {
                request: 4,
                correlation: "c-1".into(),
                agent_id: crate::domain::models::AgentId::new(),
                text: crate::adapters::share::PrivateText::new("look at the logs"),
            },
            ClientFrame::Detach,
        ]
    }

    fn sample_daemon_frames() -> Vec<DaemonFrame> {
        vec![
            DaemonFrame::AttachChallenge {
                nonce: b"server-challenge-nonce".to_vec(),
            },
            DaemonFrame::AttachAck {
                granted_mode: AttachMode::ReadWrite,
                snapshot: AttachSnapshot {
                    conversation_id: "conv-1".into(),
                    transcript: vec![],
                    permission_mode: PermissionMode::Normal,
                    channels: vec![ChannelKind::Terminal],
                    blocked_actions_waiting: 2,
                    pending_consent_cards: 0,
                    retained_approvals: 1,
                    peer_row_controls: Default::default(),
                    peer_row_revision: 0,
                    recipient_context_ids: Vec::new(),
                    withheld_tool_inputs: vec![WithheldToolInput {
                        message_id: "m-1".into(),
                        tool_call_id: "t-1".into(),
                        withheld: ToolInputWithheld::PeerTier,
                    }],
                    effort: Some(Reasoning::Effort(
                        crate::domain::models::reasoning::Effort::High,
                    )),
                },
            },
            DaemonFrame::Event(RawEvent {
                conversation_id: Some("conv-1".into()),
                timestamp_ms: 123,
                kind: RawEventKind::Provider(StreamChunk::Text {
                    content: "hi".into(),
                    parent_tool_use_id: None,
                }),
            }),
            DaemonFrame::Event(RawEvent {
                conversation_id: None,
                timestamp_ms: 1,
                kind: RawEventKind::SystemNotice {
                    level: NoticeLevel::Info,
                    message: "note".into(),
                },
            }),
            DaemonFrame::PeerRowOperation(std::sync::Arc::new(
                crate::domain::models::PeerRowOperation::Upsert {
                    revision: 1,
                    message: ChatMessage {
                        id: "row-1".into(),
                        content: "peer request".into(),
                        ..Default::default()
                    },
                    control: Some(crate::domain::models::PeerRowControl {
                        node_id: "node-1".into(),
                        item_address: None,
                        message_type: crate::domain::models::SemanticMessageType::Consultation,
                        stories: None,
                        status: None,
                        retro: None,
                        selected_for: None,
                        sender_label: "peer-1".into(),
                        stage: crate::domain::models::PeerRowStage::AwaitingOperator,
                        node_resolvable: true,
                    }),
                },
            )),
            DaemonFrame::PeerRowOperation(std::sync::Arc::new(
                crate::domain::models::PeerRowOperation::Remove {
                    revision: 2,
                    row_id: "row-1".into(),
                },
            )),
            DaemonFrame::History {
                messages: vec![],
                has_more: true,
                withheld_tool_inputs: Vec::new(),
            },
            DaemonFrame::ToolEventWithheld {
                event: RawEvent {
                    conversation_id: Some("conv-1".into()),
                    timestamp_ms: 7,
                    kind: RawEventKind::Provider(StreamChunk::ToolUse {
                        id: "t-1".into(),
                        name: "Bash".into(),
                        input: serde_json::Value::Null,
                    }),
                },
                withheld: ToolInputWithheld::TooLarge { bytes: 9_000_000 },
            },
            DaemonFrame::FrameTooLarge {
                frame: "event".into(),
                bytes: 9_000_000,
            },
            DaemonFrame::ApprovalRequest {
                request_id: RequestId::new(),
                tool: "Write".into(),
                source: ApprovalSource::ForegroundTurn {
                    conversation_id: "conv-1".into(),
                },
                risk: ToolRisk::Standard,
                summary: "config.toml…".into(),
                input_bytes: Some(42),
            },
            DaemonFrame::ApprovalInputChunk {
                request_id: RequestId("r-1".into()),
                sequence: 0,
                data: "{\"file_path\":\"config.toml\"}".into(),
            },
            DaemonFrame::ApprovalInputComplete {
                request_id: RequestId("r-1".into()),
                chunks: 1,
            },
            DaemonFrame::ApprovalRefused {
                request_id: RequestId("r-1".into()),
                reason: ApprovalRefusal::IssuedElsewhere,
            },
            DaemonFrame::ApprovalClosed {
                request_id: RequestId("r-1".into()),
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::Reply,
                target: RecipientActionTarget::Item {
                    item_id: "ri-1".into(),
                },
                outcome: RecipientActionOutcome::Applied {
                    reply: Some(RecipientReplyReceipt {
                        item_id: "ri-1".into(),
                        turn_id: "rr-answer".into(),
                        kind: crate::domain::models::ReplyKind::Answer,
                    }),
                },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::Defer,
                target: RecipientActionTarget::Item {
                    item_id: "ri-1".into(),
                },
                outcome: RecipientActionOutcome::Applied {
                    reply: Some(RecipientReplyReceipt {
                        item_id: "ri-1".into(),
                        turn_id: "rr-defer".into(),
                        kind: crate::domain::models::ReplyKind::Defer { minutes: 30 },
                    }),
                },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::ShareStatus,
                target: RecipientActionTarget::Item {
                    item_id: "ri-1".into(),
                },
                outcome: RecipientActionOutcome::Applied {
                    reply: Some(RecipientReplyReceipt {
                        item_id: "ri-1".into(),
                        turn_id: "rr-status".into(),
                        kind: crate::domain::models::ReplyKind::Status,
                    }),
                },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::ShareRetro,
                target: RecipientActionTarget::Item {
                    item_id: "ri-1".into(),
                },
                outcome: RecipientActionOutcome::Applied {
                    reply: Some(RecipientReplyReceipt {
                        item_id: "ri-1".into(),
                        turn_id: "rr-retro".into(),
                        kind: crate::domain::models::ReplyKind::Retro,
                    }),
                },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::Acknowledge,
                target: RecipientActionTarget::Item {
                    item_id: "ri-1".into(),
                },
                outcome: RecipientActionOutcome::Idempotent,
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::Response,
                target: RecipientActionTarget::Node {
                    node_id: "node-1".into(),
                },
                outcome: RecipientActionOutcome::Applied { reply: None },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::Reply,
                target: RecipientActionTarget::Item {
                    item_id: "missing".into(),
                },
                outcome: RecipientActionOutcome::Refused {
                    error: ProtocolError::Malformed("recipient item not found".into()),
                },
            },
            DaemonFrame::TeamSendStarted {
                request: "send-1".into(),
                action: SendActionId::from_replay("sa_action"),
                recipients: Vec::new(),
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 0,
                outcome: TeamSendOutcome::Delivered,
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 1,
                outcome: TeamSendOutcome::Declined,
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 2,
                outcome: TeamSendOutcome::AwaitingApproval,
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 3,
                outcome: TeamSendOutcome::AcceptedWithoutItem,
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 4,
                outcome: TeamSendOutcome::AskedQuestion {
                    task_id: "task-1".into(),
                },
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 5,
                outcome: TeamSendOutcome::Unreachable {
                    cause: Some(TeamSendCause {
                        kind: TeamSendCauseKind::Ratified,
                        text: "unavailable".into(),
                    }),
                },
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 6,
                outcome: TeamSendOutcome::Unreachable {
                    cause: Some(TeamSendCause {
                        kind: TeamSendCauseKind::PeerInfluenced,
                        text: "peer influenced".into(),
                    }),
                },
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 7,
                outcome: TeamSendOutcome::Unreachable { cause: None },
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 8,
                outcome: TeamSendOutcome::NoUsableAnswer,
            },
            DaemonFrame::TeamSendSettled {
                request: "send-1".into(),
                index: 9,
                outcome: TeamSendOutcome::NotSent,
            },
            DaemonFrame::TeamProposal {
                proposal: "tp_send".into(),
                recipients: vec!["lena-po".into(), "jun-dev".into()],
                message_type: SemanticMessageType::ArchitectureUpdate,
                body: "Exact body\n\ttabs and e\u{301}界".into(),
            },
            DaemonFrame::TeamProposalClosed {
                proposal: "tp_dismiss".into(),
                outcome: TeamProposalCloseOutcome::Dismissed,
            },
            DaemonFrame::TeamProposalClosed {
                proposal: "tp_withdraw".into(),
                outcome: TeamProposalCloseOutcome::Withdrawn,
            },
            DaemonFrame::TeamProposalClosed {
                proposal: "tp_refused".into(),
                outcome: TeamProposalCloseOutcome::Refused {
                    reason: "That proposal is no longer waiting. Nothing was sent.".into(),
                },
            },
            DaemonFrame::TeamViewChunk {
                request: "board-1".into(),
                sequence: 0,
                view: "Distribution ".into(),
            },
            DaemonFrame::TeamViewChunk {
                request: "board-1".into(),
                sequence: 1,
                view: "board".into(),
            },
            DaemonFrame::TeamViewDone {
                request: "board-1".into(),
                chunks: 2,
            },
            DaemonFrame::TeamRetractPreviewed {
                request: "retract-1".into(),
                preview: TeamRetractPreviewView::Card {
                    peer: "alice".into(),
                    item_id: "ri_a".into(),
                    body: "Exact card".into(),
                    armed: true,
                },
            },
            DaemonFrame::TeamRetractPreviewed {
                request: "retract-2".into(),
                preview: TeamRetractPreviewView::Answer {
                    message: "Nothing was marked.".into(),
                },
            },
            DaemonFrame::TeamRetractAnswered {
                request: "retract-1".into(),
                message: "Retracted.".into(),
            },
            DaemonFrame::TeamStatusResult {
                request: "status-1".into(),
                message: "Team status".into(),
            },
            DaemonFrame::SenderConsentRevoked {
                request: "untrust-1".into(),
                alias: "alice".into(),
                message: "Revoked trust".into(),
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::TeamSend,
                target: RecipientActionTarget::Request {
                    request: "send-refused".into(),
                },
                outcome: RecipientActionOutcome::Refused {
                    error: ProtocolError::ReadOnly,
                },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::TeamBoard,
                target: RecipientActionTarget::Request {
                    request: "board-refused".into(),
                },
                outcome: RecipientActionOutcome::Refused {
                    error: ProtocolError::PeerVerification("trusted-local only".into()),
                },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::TeamStatus,
                target: RecipientActionTarget::Request {
                    request: "status-refused".into(),
                },
                outcome: RecipientActionOutcome::Refused {
                    error: ProtocolError::Internal("unavailable".into()),
                },
            },
            DaemonFrame::RecipientActionResult {
                action: RecipientAction::RevokeSenderConsent,
                target: RecipientActionTarget::Request {
                    request: "untrust-refused".into(),
                },
                outcome: RecipientActionOutcome::Refused {
                    error: ProtocolError::Internal("append failed".into()),
                },
            },
            DaemonFrame::ActiveTurn {
                generation: Some(TurnGeneration(7)),
            },
            DaemonFrame::ActiveTurn { generation: None },
            DaemonFrame::InterruptResult {
                generation: TurnGeneration(7),
                outcome: InterruptOutcome::Interrupted,
            },
            DaemonFrame::InterruptResult {
                generation: TurnGeneration(7),
                outcome: InterruptOutcome::Refused {
                    reason: InterruptRefusal::Stale,
                },
            },
            DaemonFrame::SteerOutcome {
                request: 8,
                outcome: SteerOutcome::Refused {
                    reason: SteerRefusal::Occupied,
                },
            },
            DaemonFrame::SteerOutcome {
                request: 8,
                outcome: SteerOutcome::Sent,
            },
            DaemonFrame::EffortResult {
                request: 5,
                outcome: EffortOutcome::Applied {
                    view: EffortView {
                        requested: Reasoning::Effort(crate::domain::models::reasoning::Effort::Low),
                        own: true,
                        effective: Some(Reasoning::Effort(
                            crate::domain::models::reasoning::Effort::Low,
                        )),
                        note: Some("adjusted".into()),
                        levels: vec![Reasoning::ModelDefault, Reasoning::Off],
                        known: true,
                    },
                },
            },
            DaemonFrame::EffortResult {
                request: 6,
                outcome: EffortOutcome::Refused {
                    reason: EffortRefusal::ReadOnly,
                },
            },
            DaemonFrame::InstructResult {
                request: 4,
                correlation: "c-1".into(),
                outcome: InstructOutcome::Accepted,
            },
            DaemonFrame::InstructResult {
                request: 5,
                correlation: "c-2".into(),
                outcome: InstructOutcome::Refused {
                    reason: "That agent is not running. Nothing was sent.".into(),
                },
            },
            DaemonFrame::Detached,
            DaemonFrame::Error(ProtocolError::VersionMismatch {
                daemon: PROTOCOL_VERSION,
                client: PROTOCOL_VERSION + 1,
            }),
            DaemonFrame::Error(ProtocolError::ReadOnly),
            DaemonFrame::Error(ProtocolError::AttachProof("bad signature".into())),
        ]
    }

    #[test]
    fn every_client_frame_round_trips_through_json() {
        for frame in sample_client_frames() {
            let bytes = serde_json::to_vec(&frame).unwrap();
            let back: ClientFrame = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(format!("{frame:?}"), format!("{back:?}"));
        }
    }

    #[test]
    fn every_daemon_frame_round_trips_through_json() {
        for frame in sample_daemon_frames() {
            let bytes = serde_json::to_vec(&frame).unwrap();
            let back: DaemonFrame = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(format!("{frame:?}"), format!("{back:?}"));
        }
    }

    #[tokio::test]
    async fn frames_round_trip_over_a_duplex_stream() {
        // Deterministic in-memory pipe — no real socket needed.
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let sent = sample_client_frames();
        let sent_for_task = sent.clone();
        let writer = tokio::spawn(async move {
            for f in &sent_for_task {
                write_frame(&mut a, f).await.unwrap();
            }
            // Drop `a` → clean EOF for the reader.
            drop(a);
        });

        let mut received: Vec<ClientFrame> = Vec::new();
        while let Some(f) = read_frame::<_, ClientFrame>(&mut b).await.unwrap() {
            received.push(f);
        }
        writer.await.unwrap();
        assert_eq!(received.len(), sent.len());
        for (s, r) in sent.iter().zip(received.iter()) {
            assert_eq!(format!("{s:?}"), format!("{r:?}"));
        }
    }

    #[tokio::test]
    async fn v7_proposal_frames_preserve_exact_snapshot_without_a2a_features() {
        let bytes = br#"{"teamProposal":{"proposal":"tp_exact","recipients":["jun-dev","lena-po"],"message_type":"architecture_update","body":"  exact\n\tbody \u00e9\u754c  "}}"#;
        let frame: DaemonFrame = serde_json::from_slice(bytes).unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        write_frame(&mut writer, &frame).await.unwrap();
        let decoded = read_frame::<_, DaemonFrame>(&mut reader)
            .await
            .unwrap()
            .unwrap();
        let DaemonFrame::TeamProposal {
            proposal,
            recipients,
            message_type,
            body,
        } = decoded
        else {
            panic!("feature-independent client must decode the v7 proposal snapshot");
        };
        assert_eq!(proposal, "tp_exact");
        assert_eq!(
            recipients,
            ["jun-dev", "lena-po"],
            "proposal recipient order is immutable"
        );
        assert_eq!(message_type, SemanticMessageType::ArchitectureUpdate);
        assert_eq!(
            body.as_bytes(),
            "  exact\n\tbody é界  ".as_bytes(),
            "proposal body bytes must survive the feature-independent frame path"
        );
        write_frame(&mut writer, &ClientFrame::EnableTeamProposals)
            .await
            .unwrap();
        assert!(matches!(
            read_frame::<_, ClientFrame>(&mut reader).await.unwrap(),
            Some(ClientFrame::EnableTeamProposals)
        ));
        for (token, expected) in [
            ("send", TeamProposalDecision::Send),
            ("dismiss", TeamProposalDecision::Dismiss),
        ] {
            let frame: ClientFrame = serde_json::from_value(serde_json::json!({
                "teamProposalDecision": {"proposal": "tp_exact", "decision": token}
            }))
            .unwrap();
            assert!(
                matches!(frame, ClientFrame::TeamProposalDecision { proposal, decision }
                if proposal == "tp_exact" && decision == expected)
            );
        }
        assert!(
            serde_json::from_value::<ClientFrame>(serde_json::json!({
                "teamProposalDecision": {"proposal": "tp_exact", "decision": "always"}
            }))
            .is_err(),
            "proposal decisions must never gain an always/grant variant"
        );
        for outcome in [
            TeamProposalCloseOutcome::Dismissed,
            TeamProposalCloseOutcome::Withdrawn,
            TeamProposalCloseOutcome::Refused {
                reason: "Nothing was sent.".into(),
            },
        ] {
            let frame = DaemonFrame::TeamProposalClosed {
                proposal: "tp_exact".into(),
                outcome: outcome.clone(),
            };
            write_frame(&mut writer, &frame).await.unwrap();
            assert!(
                matches!(
                    read_frame::<_, DaemonFrame>(&mut reader).await.unwrap().unwrap(),
                    DaemonFrame::TeamProposalClosed { proposal, outcome: decoded }
                        if proposal == "tp_exact" && decoded == outcome
                ),
                "feature-independent clients must decode every proposal close outcome"
            );
        }
    }

    #[tokio::test]
    async fn read_frame_returns_none_on_immediate_eof() {
        let (a, mut b) = tokio::io::duplex(16);
        drop(a);
        let got: Option<ClientFrame> = read_frame(&mut b).await.unwrap();
        assert!(got.is_none(), "clean EOF must read as None, not an error");
    }

    #[tokio::test]
    async fn oversized_length_prefix_is_rejected_before_alloc() {
        let (mut a, mut b) = tokio::io::duplex(16);
        // Write a length prefix above the cap, then drop.
        let huge = (MAX_FRAME_BYTES + 1).to_be_bytes();
        a.write_all(&huge).await.unwrap();
        drop(a);
        let err = read_frame::<_, ClientFrame>(&mut b).await.unwrap_err();
        assert!(matches!(err, FrameError::TooLarge(_, _)));
    }

    #[test]
    fn client_event_is_the_raw_event_projection() {
        // Compile-time proof that ClientEvent IS RawEvent (one projection, AC2).
        fn identity(e: ClientEvent) -> RawEvent {
            e
        }
        let _ = identity;
    }
}

#[cfg(test)]
mod selection_version_tests {
    use super::*;
    #[test]
    fn story21_2_attached_interrupt_requires_attach_protocol_sixteen() {
        const { assert!(PROTOCOL_VERSION >= 16) };
    }

    #[test]
    fn story21_2_interrupt_frames_have_the_pinned_wire_shape() {
        let interrupt = ClientFrame::InterruptTurn {
            generation: TurnGeneration(9),
        };
        assert_eq!(
            serde_json::to_value(&interrupt).unwrap(),
            serde_json::json!({"interruptTurn": {"generation": 9}})
        );
        let projection = DaemonFrame::ActiveTurn {
            generation: Some(TurnGeneration(9)),
        };
        assert_eq!(
            serde_json::to_value(&projection).unwrap(),
            serde_json::json!({"activeTurn": {"generation": 9}})
        );
        let result = DaemonFrame::InterruptResult {
            generation: TurnGeneration(9),
            outcome: InterruptOutcome::Refused {
                reason: InterruptRefusal::PeerTier,
            },
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::json!({"interruptResult": {
                "generation": 9,
                "outcome": {"refused": {"reason": "peerTier"}}
            }})
        );
    }

    /// Protocol 17: the shapes of the new frames are pinned (a v17 peer on the other side reads
    /// exactly these), including that no steering outcome carries the text.
    #[test]
    fn proto17_new_frames_have_the_pinned_wire_shape() {
        let steer = ClientFrame::Steer {
            request: 2,
            generation: TurnGeneration(9),
            text: "t".into(),
        };
        assert_eq!(
            serde_json::to_value(&steer).unwrap(),
            serde_json::json!({"steer": {"request": 2, "generation": 9, "text": "t"}})
        );
        let outcome = DaemonFrame::SteerOutcome {
            request: 2,
            outcome: SteerOutcome::Refused {
                reason: SteerRefusal::WrongOrigin,
            },
        };
        assert_eq!(
            serde_json::to_value(&outcome).unwrap(),
            serde_json::json!({"steerOutcome": {"request": 2, "outcome": {"refused": {"reason": "wrongOrigin"}}}})
        );
        assert_eq!(
            serde_json::to_value(DaemonFrame::SteerOutcome {
                request: 1,
                outcome: SteerOutcome::Queued
            })
            .unwrap(),
            serde_json::json!({"steerOutcome": {"request": 1, "outcome": "queued"}})
        );
        let set = ClientFrame::SetEffort {
            request: 3,
            effort: Reasoning::Effort(crate::domain::models::reasoning::Effort::High),
        };
        assert_eq!(
            serde_json::to_value(&set).unwrap(),
            serde_json::json!({"setEffort": {"request": 3, "effort": "high"}})
        );
        assert_eq!(
            serde_json::to_value(ClientFrame::InspectEffort { request: 4 }).unwrap(),
            serde_json::json!({"inspectEffort": {"request": 4}})
        );
        // An absent snapshot effort adds no key: a default snapshot is byte-identical to v16's.
        let v16_snapshot = serde_json::json!({
            "conversationId": "c", "transcript": [], "permissionMode": "normal",
            "channels": [], "blockedActionsWaiting": 0
        });
        let snapshot: AttachSnapshot = serde_json::from_value(v16_snapshot).unwrap();
        assert_eq!(snapshot.effort, None);
        assert!(!serde_json::to_string(&snapshot).unwrap().contains("effort"));
    }

    #[test]
    fn story19_25_retro_share_frame_decodes_closed_manifest_fields() {
        let raw = serde_json::json!({"shareRecipientRetro":{"item_id":"ri-retro","leave_out":["replyTimes"],"decline":false}});
        let frame: ClientFrame =
            serde_json::from_value(raw.clone()).expect("typed retrospective share act");
        assert_eq!(serde_json::to_value(frame).unwrap(), raw);
        let bad = serde_json::json!({"shareRecipientRetro":{"item_id":"ri-retro","leave_out":["content"],"decline":false}});
        assert!(serde_json::from_value::<ClientFrame>(bad).is_err());
    }

    #[test]
    fn story19_23_selection_frame_round_trips_under_the_current_attach_protocol() {
        let frame = ClientFrame::TeamSend {
            request: "selection".into(),
            recipients: vec![],
            text: "body".into(),
            message_type: None,
            subject: None,
            stories: None,
            holders_of: Some(crate::domain::models::StorySelector::parse("S1").unwrap()),
        };
        let mut raw = serde_json::to_value(&frame).unwrap();
        assert_eq!(raw["teamSend"]["recipients"], serde_json::json!([]));
        assert_eq!(
            raw["teamSend"]["holders_of"],
            serde_json::json!({"stories":["S1"]})
        );
        let decoded = serde_json::from_value::<ClientFrame>(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), raw);
        raw["teamSend"]
            .as_object_mut()
            .unwrap()
            .remove("holders_of");
        assert!(matches!(
            serde_json::from_value::<ClientFrame>(raw).unwrap(),
            ClientFrame::TeamSend {
                holders_of: None,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod selection_started_tests {
    use super::*;

    #[test]
    fn story19_23_plain_start_bytes_unchanged_and_selected_aliases_round_trip() {
        let legacy = r#"{"teamSendStarted":{"request":"r","action":"sa_legacy"}}"#;
        let frame: DaemonFrame = serde_json::from_str(legacy).unwrap();
        assert_eq!(serde_json::to_string(&frame).unwrap(), legacy);
        let mut raw: serde_json::Value = serde_json::from_str(legacy).unwrap();
        raw["teamSendStarted"]["recipients"] = serde_json::json!(["jun", "aisha"]);
        let frame: DaemonFrame = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(frame).unwrap(), raw);
    }
}

#[cfg(test)]
mod read_only_text_tests {
    use super::*;

    #[test]
    fn story21_14_a_read_only_attachment_says_who_has_write_access() {
        assert_eq!(
            ProtocolError::ReadOnly.to_string(),
            "this attachment is read-only; another client already has write access"
        );
    }

    /// Two producers feed one writer queue (the TUI shape) over a sink that takes
    /// 3 bytes per write. Every frame must come out whole and in producer order.
    #[tokio::test]
    async fn afd_serialized_writes_survive_short_writes() {
        use super::test_sink::ShortSink;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ClientFrame>();
        let producers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|who| {
                let tx = tx.clone();
                tokio::spawn(async move {
                    for i in 0..12 {
                        let text = format!("{who}-{i}-{}", "x".repeat(i * 7));
                        tx.send(ClientFrame::UserMessage {
                            text,
                            images: Vec::new(),
                        })
                        .unwrap();
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        drop(tx);
        for p in producers {
            p.await.unwrap();
        }
        let mut sink = ShortSink::new(3, None);
        while let Some(frame) = rx.recv().await {
            write_frame(&mut sink, &frame).await.unwrap();
        }
        let mut reader = &sink.bytes[..];
        let mut seen = Vec::new();
        while let Some(frame) = read_frame::<_, ClientFrame>(&mut reader).await.unwrap() {
            let ClientFrame::UserMessage { text, .. } = frame else {
                panic!("unexpected frame");
            };
            seen.push(text);
        }
        for who in ["a", "b"] {
            let mine: Vec<_> = seen.iter().filter(|t| t.starts_with(who)).collect();
            assert_eq!(mine.len(), 12, "{who}: every frame decodes whole");
            for (i, text) in mine.iter().enumerate() {
                assert_eq!(**text, format!("{who}-{i}-{}", "x".repeat(i * 7)));
            }
        }
        assert_eq!(seen.len(), 24);
    }

    /// A write that cannot finish reports the error; the bytes already accepted
    /// are a strict prefix of the one encoded frame, and an over-cap body writes
    /// nothing at all.
    #[tokio::test]
    async fn afd_failed_write_leaves_one_prefix_and_oversize_writes_nothing() {
        use super::test_sink::ShortSink;
        let frame = ClientFrame::UserMessage {
            text: "y".repeat(40),
            images: Vec::new(),
        };
        let mut whole = Vec::new();
        write_frame(&mut whole, &frame).await.unwrap();
        let mut sink = ShortSink::new(5, Some(9));
        let err = write_frame(&mut sink, &frame).await.unwrap_err();
        assert!(matches!(err, FrameError::Io(_)), "{err}");
        assert_eq!(sink.bytes, whole[..9]);
        assert_eq!(sink.calls_after_failure, 0);

        let mut sink = ShortSink::new(5, None);
        let big = ClientFrame::UserMessage {
            text: "z".repeat(MAX_FRAME_BYTES as usize),
            images: Vec::new(),
        };
        let err = write_frame(&mut sink, &big).await.unwrap_err();
        assert!(
            matches!(err, FrameError::TooLarge(_, MAX_FRAME_BYTES)),
            "{err}"
        );
        assert!(sink.bytes.is_empty());
    }
}
