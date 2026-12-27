//! The roster's requests and answers on the attach wire (Story 26.5, U4).
//!
//! The roster itself (`RosterView`) is pushed by the daemon; these are the writer's acts on one
//! thing in it. Every act names its target exactly and the version it was seen at, and the
//! daemon re-reads both, and the writer lease, at the moment of the effect. The frames that carry
//! them are `ClientFrame::Roster` and `DaemonFrame::RosterResult`.

use serde::{Deserialize, Serialize};

use crate::domain::models::roster::{TargetKey, TargetRef};

/// How the writer answers one offered dialog or held message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RosterAnswer {
    /// Allow the exact call once (a tool offer).
    Allow,
    Deny,
    /// One of the answers a question offered, by its id.
    Choose(String),
    /// Release a held peer message.
    Release,
    /// Discard a held peer message.
    Discard,
}

/// One act of the writer on the roster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RosterRequest {
    /// Open what a row or a target is. `generation` is `Some` when `target` came from a
    /// roster target (the daemon refuses a version that moved), `None` for a row's own `open`.
    Open {
        target: TargetRef,
        generation: Option<u64>,
    },
    /// Instruct a local child, or send to one thread.
    Send {
        target: TargetKey,
        generation: u64,
        body: String,
    },
    /// Stop a local child.
    Revoke { target: TargetKey, generation: u64 },
    /// Answer an offered dialog or decide a held message.
    Decide {
        target: TargetKey,
        generation: u64,
        answer: RosterAnswer,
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
}

/// The answer to a [`RosterRequest`], to its connection alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RosterOutcome {
    Opened {
        target: TargetKey,
        detail: RosterDetail,
    },
    /// The act was handed to the owning dispatcher, which accepted it.
    Done {
        target: TargetKey,
    },
    Refused {
        reason: String,
    },
    /// The target is gone or moved since it was seen: nothing happened.
    Stale,
}

/// Said to a connection that is not the current writer.
pub const NOT_WRITER_WORDS: &str = "Read-only: writer permission lost.";
/// Said to a peer-tier connection.
pub const PEER_WORDS: &str = "The roster is this host's own attachment only.";
