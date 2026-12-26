//! What a guest is shown of the session, and the bytes it travels in (Story 26.4, slice S2).
//!
//! Two paths feed a reader and both end here, so both carry the same disclosure: the
//! history ([`rows_of`], the first load) and the live entries ([`project_peer_delta`]). A
//! row is prose and a tool's name with whether it failed, and nothing else: no tool input, no
//! tool result text, no thinking, no provider call id, no notice or error text. The match
//! over what a live event may carry is an allow-list; an event kind this file does not name
//! reaches nobody.
//!
//! The bytes of a snapshot ([`SnapshotData`]) and of a live entry ([`PeerDelta`]) are compact
//! JSON, bounded before they are read ([`decode_snapshot`], [`decode_delta`]).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::wire::{MAX_CHUNK_BYTES, MAX_SNAPSHOT_BYTES};
use crate::domain::models::{ChatMessage, MessageRole, StreamChunk};
use crate::infrastructure::runtime::event_bus::{RawEvent, RawEventKind};

/// The most characters of one live text entry, so that an entry stays far inside a chunk
/// whatever the characters weigh.
const MAX_DELTA_TEXT_BYTES: usize = 8 * 1024;

/// Speaker of a row: what the operator typed, the agent's own words, or another host's.
pub const USER: &str = "user";
pub const AGENT: &str = "agent";
pub const PEER: &str = "peer";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ProjectionError {
    #[error("the bytes are larger than a share entry may be")]
    TooLarge,
    #[error("the bytes are not a share entry")]
    Malformed,
}

/// A tool a row stands for: its name and whether it failed. Nothing it was given or returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerTool {
    pub name: String,
    pub is_error: bool,
}

/// One row of the first load. The fields are those of the reader's row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerRow {
    pub id: String,
    pub speaker: String,
    pub text: String,
    pub tool: Option<PeerTool>,
}

/// The first load, as assembled from its chunks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SnapshotData {
    pub rows: Vec<PeerRow>,
    /// Older rows the bound left out.
    pub omitted_before: bool,
}

/// One live entry. Tool calls are named by a digest of the provider's id, never the id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum PeerDelta {
    /// Words of the open text row of `speaker`; the first opens it.
    Text { speaker: String, text: String },
    /// A tool began: a row of its own.
    ToolStart { call: String, name: String },
    /// That tool finished.
    ToolDone { call: String, is_error: bool },
    /// The model's response ended: the next words open a new row.
    TurnEnd,
}

/// The digest a tool call is named by on the wire: eight bytes of SHA-256 of the provider's id.
fn call_digest(id: &str) -> String {
    let digest = Sha256::digest(id.as_bytes());
    hex::encode(&digest[..8])
}

/// What a row of another party's text (a paired peer, a local session, a room, a background
/// result) is shown as to a link holder: one fixed sentence, never the words.
pub const PEER_TEXT_WITHHELD: &str =
    "A message from another party reached this session. Its text is not shared.";

fn speaker_of(message: &ChatMessage) -> Option<&'static str> {
    // The mark wins over the role: the daemon stores a peer's message as a row of the user's
    // role, and it is not the operator's.
    if message.is_peer_display() {
        return Some(PEER);
    }
    match message.role {
        MessageRole::User => Some(USER),
        MessageRole::Assistant => Some(AGENT),
        MessageRole::System => None,
    }
}

/// The rows of the history a guest sees. Allow-list: a row is its id, speaker and prose, and
/// each tool call is a row of its own with the tool's name and its error flag.
#[must_use]
pub fn rows_of(transcript: &[ChatMessage]) -> Vec<PeerRow> {
    let mut rows = Vec::new();
    for message in transcript {
        let Some(speaker) = speaker_of(message) else {
            continue;
        };
        if !message.content.is_empty() {
            rows.push(PeerRow {
                id: message.id.clone(),
                speaker: speaker.to_owned(),
                text: if speaker == PEER {
                    PEER_TEXT_WITHHELD.to_owned()
                } else {
                    message.content.clone()
                },
                tool: None,
            });
        }
        for (index, call) in message.tool_calls.iter().enumerate() {
            rows.push(PeerRow {
                id: format!("{}#{index}", message.id),
                speaker: AGENT.to_owned(),
                text: String::new(),
                tool: Some(PeerTool {
                    name: call.name.clone(),
                    is_error: call.result.as_ref().is_some_and(|result| result.is_error),
                }),
            });
        }
    }
    rows
}

/// The live entry for one event of the bus, or nothing. Only a model response's own words, the
/// name of a tool and whether it failed, and the end of a response leave this function.
#[must_use]
pub fn project_peer_delta(event: &RawEvent) -> Option<PeerDelta> {
    // Another party's words never cross, live either: its row appears, as the fixed sentence,
    // in the next first load.
    let (speaker, chunk) = match &event.kind {
        RawEventKind::Provider(chunk) => (AGENT, chunk),
        _ => return None,
    };
    match chunk {
        // A subagent's words belong to its tool call, not to the conversation.
        StreamChunk::Text {
            content,
            parent_tool_use_id: None,
        } if !content.is_empty() => Some(PeerDelta::Text {
            speaker: speaker.to_owned(),
            text: content.clone(),
        }),
        StreamChunk::ToolUse { id, name, .. } => Some(PeerDelta::ToolStart {
            call: call_digest(id),
            name: name.clone(),
        }),
        StreamChunk::ToolResult { id, is_error, .. } => Some(PeerDelta::ToolDone {
            call: call_digest(id),
            is_error: *is_error,
        }),
        StreamChunk::TurnComplete { .. } => Some(PeerDelta::TurnEnd),
        _ => None,
    }
}

/// A live entry as the bytes of one `Delta`. A text longer than an entry may be is split at
/// character boundaries into several, in order.
#[must_use]
pub fn encode_delta(delta: &PeerDelta) -> Vec<Vec<u8>> {
    let encode = |delta: &PeerDelta| serde_json::to_vec(delta).unwrap_or_default();
    match delta {
        PeerDelta::Text { speaker, text } if text.len() > MAX_DELTA_TEXT_BYTES => {
            let mut parts = Vec::new();
            let mut rest = text.as_str();
            while !rest.is_empty() {
                let mut end = rest.len().min(MAX_DELTA_TEXT_BYTES);
                while !rest.is_char_boundary(end) {
                    end -= 1;
                }
                let (head, tail) = rest.split_at(end);
                parts.push(encode(&PeerDelta::Text {
                    speaker: speaker.clone(),
                    text: head.to_owned(),
                }));
                rest = tail;
            }
            parts
        }
        other => vec![encode(other)],
    }
}

/// # Errors
/// [`ProjectionError`] for bytes over an entry's size or that are not an entry.
pub fn decode_delta(bytes: &[u8]) -> Result<PeerDelta, ProjectionError> {
    if bytes.len() > MAX_CHUNK_BYTES {
        return Err(ProjectionError::TooLarge);
    }
    serde_json::from_slice(bytes).map_err(|_| ProjectionError::Malformed)
}

/// The first load as bytes: the newest rows that fit [`MAX_SNAPSHOT_BYTES`], oldest dropped
/// whole first, with `omitted_before` set when any was.
#[must_use]
pub fn encode_snapshot(mut rows: Vec<PeerRow>, already_omitted: bool) -> Vec<u8> {
    let sizes: Vec<usize> = rows
        .iter()
        .map(|row| serde_json::to_vec(row).map_or(0, |bytes| bytes.len()) + 1)
        .collect();
    // The two fixed keys and the brackets are well under a kilobyte.
    let mut total: usize = sizes.iter().sum::<usize>() + 1024;
    let mut dropped = 0;
    while total > MAX_SNAPSHOT_BYTES && dropped < sizes.len() {
        total -= sizes[dropped];
        dropped += 1;
    }
    rows.drain(..dropped);
    let data = SnapshotData {
        rows,
        omitted_before: already_omitted || dropped > 0,
    };
    serde_json::to_vec(&data).unwrap_or_default()
}

/// # Errors
/// [`ProjectionError`] for bytes over the snapshot bound or that are not a snapshot.
pub fn decode_snapshot(bytes: &[u8]) -> Result<SnapshotData, ProjectionError> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(ProjectionError::TooLarge);
    }
    serde_json::from_slice(bytes).map_err(|_| ProjectionError::Malformed)
}
