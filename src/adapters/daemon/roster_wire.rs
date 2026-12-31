//! The roster's requests and answers on the attach wire (Story 26.5, U4).
//!
//! The roster itself (`RosterView`) is pushed by the daemon; the one act on it is to open a
//! thing in it. The act names its target exactly and the version it was seen at, and the
//! daemon re-reads both, and the writer lease, at the moment of the effect. Answering is not
//! here: a dialog is answered through the guest-link surface, a held message through the held
//! surface, and a reply through the thread, each of which judges the lease itself. The frames
//! that carry it are `ClientFrame::Roster` and `DaemonFrame::RosterResult`.

use serde::{Deserialize, Serialize};

use crate::domain::models::roster::{TargetKey, TargetRef};

/// The writer's act on the roster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RosterRequest {
    /// Open what a row or a target is. `generation` is `Some` when `target` came from a
    /// roster target (the daemon refuses a version that moved), `None` for a row's own `open`.
    Open {
        target: TargetRef,
        generation: Option<u64>,
    },
}

/// What opening a target shows. Never more than the writer is entitled to read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RosterDetail {
    /// A local child's page: what it is, what it is doing and what it has spent.
    Child { page: String },
    /// A paired peer's thread: read it with the thread read of this alias.
    Thread { alias: String },
    /// One offered dialog: the exact call or question, and the answers it offers.
    Decision {
        text: String,
        choices: Vec<(String, String)>,
    },
    /// An item of a shared room that still waits for this operator: the client opens the
    /// room's own card for the target it asked about. Never the call, the contribution or the
    /// invite's terms.
    Room { room_name: String },
}

/// The answer to a [`RosterRequest`], to its connection alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RosterOutcome {
    Opened {
        target: TargetKey,
        detail: RosterDetail,
    },
    Refused {
        reason: String,
    },
    /// The target is gone or moved since it was seen: nothing happened.
    Stale,
}

/// What became of one instruction to a local child (`ClientFrame::InstructChild`), said to the
/// connection that sent it. Never a claim the child read or followed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum InstructOutcome {
    /// The daemon put the instruction into the child's mailbox. That is all it says.
    Accepted,
    /// Nothing was sent; `reason` is a sentence for the operator.
    Refused { reason: String },
}

/// The longest instruction, in bytes (the standalone editor's own bound).
pub const INSTRUCT_MAX_BYTES: usize = 8 * 1024;
/// The longest correlation a send may carry.
pub const INSTRUCT_MAX_CORRELATION: usize = 256;

/// Said to a connection that is not the current writer.
pub const NOT_WRITER_WORDS: &str = "Read-only: writer permission lost.";
/// Said to a peer-tier connection.
pub const PEER_WORDS: &str = "The roster is this host's own attachment only.";
