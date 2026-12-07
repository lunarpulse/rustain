//! Tool-output offload (Epic 23 R5, ADR-23-3-01): the reference, receipt, bounded
//! excerpt and read-back page, as pure types and projections.
//!
//! An oversized text result is kept by the trusted session store; the model sees a
//! marked prefix and an opaque reference, and reads the rest through [`READ_TOOL_NAME`]
//! in bounded pages. Nothing here performs I/O.

use serde::{Deserialize, Serialize};
use std::ops::Range;
use thiserror::Error;

use super::{ChatMessage, ToolDefinition};

/// Default trusted byte limit above which a text result is offloaded.
pub const OFFLOAD_THRESHOLD_DEFAULT_BYTES: usize = 64 * 1024;
/// The smallest limit a store accepts: the marker alone would otherwise outweigh the body.
pub const OFFLOAD_THRESHOLD_MIN_BYTES: usize = 256;
/// Largest original body a store keeps.
pub const OFFLOAD_BODY_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Integrity chunk size: a page read verifies only the chunks it touches.
pub const OFFLOAD_CHUNK_BYTES: u64 = 1024 * 1024;
/// Cap on the excerpt prefix (also capped by the threshold, so it is never the whole body).
pub const EXCERPT_PREFIX_BYTES: usize = 1024;
/// Largest body slice one read page carries.
pub const READ_PAGE_MAX_BYTES: usize = 12 * 1024;
/// Cap on an entire encoded read page (header line plus body slice).
pub const READ_PAGE_ENCODED_CAP: usize = 16 * 1024;
/// The dedicated model tool that reads an issued reference.
pub const READ_TOOL_NAME: &str = "ReadToolOutput";

const PROGRESS_LINE_MAX_BYTES: usize = 512;
const HANDLE_PREFIX: &str = "tout1-";
const HANDLE_HEX_LEN: usize = 32;
const RECEIPT_VERSION: u32 = 1;

/// Whether a completed result raises the turn's context taint (peer or web content).
pub fn result_taints_context(tool_name: &str, is_error: bool) -> bool {
    !is_error
        && (tool_name.starts_with("a2a__")
            || (cfg!(feature = "web-fetch") && tool_name == "WebFetch"))
}

/// One progress-tail line as an observer may see it: bounded, and withheld when it looks like a
/// credential. The final result is judged separately; this is the earlier publication point.
pub fn progress_line(line: &str) -> String {
    if crate::domain::services::secret_scan::scan_for_secrets(line).is_some() {
        return "[line withheld: possible credential]".to_owned();
    }
    let mut end = line.len().min(PROGRESS_LINE_MAX_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    if end == line.len() {
        line.to_owned()
    } else {
        format!(
            "{}… [line cut at {PROGRESS_LINE_MAX_BYTES} bytes]",
            &line[..end]
        )
    }
}

/// Results that never enter the store: the reader's own pages (a page must not recursively
/// offload itself), and the `task` handoff and team-proposal results, whose operator-only
/// frames and fields the model-visible read-back must never be able to recover.
pub fn offload_exempt(tool_name: &str) -> bool {
    tool_name == READ_TOOL_NAME
        || tool_name == "task"
        || tool_name == super::team_proposal::TEAM_PROPOSAL_TOOL_NAME
}

/// A versioned, opaque, random reference. It names no path and no digest, and possessing
/// it grants nothing by itself: every read is authorized against the calling session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OffloadHandle(String);

impl OffloadHandle {
    /// Build a handle from 16 bytes of operating-system randomness.
    pub fn from_random(bytes: [u8; 16]) -> Self {
        Self(format!("{HANDLE_PREFIX}{}", hex::encode(bytes)))
    }

    /// The handle spelled exactly `tout1-` plus 32 lowercase hexadecimal digits.
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text.strip_prefix(HANDLE_PREFIX)?;
        is_handle_digits(digits).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_handle_digits(digits: &str) -> bool {
    digits.len() == HANDLE_HEX_LEN
        && digits
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Every well-formed handle spelled in `text`, in order.
pub fn handles_in(text: &str) -> Vec<OffloadHandle> {
    text.match_indices(HANDLE_PREFIX)
        .filter_map(|(at, _)| {
            let end = at + HANDLE_PREFIX.len() + HANDLE_HEX_LEN;
            text.get(at..end).and_then(OffloadHandle::parse)
        })
        .collect()
}

/// Handles carried by the tool results of `messages` (what a rewind discards).
pub fn handles_in_messages(messages: &[ChatMessage]) -> Vec<OffloadHandle> {
    messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .filter_map(|call| call.result.as_ref())
        .flat_map(|result| handles_in(&result.content))
        .collect()
}

/// Handles only the rows from `keep` on carry: what cutting `messages` to `keep` rows discards.
pub fn discarded_handles(messages: &[ChatMessage], keep: usize) -> Vec<OffloadHandle> {
    let (kept, cut) = messages.split_at(keep.min(messages.len()));
    let still = handles_in_messages(kept);
    let mut gone = handles_in_messages(cut);
    gone.retain(|handle| !still.contains(handle));
    gone.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    gone.dedup();
    gone
}

/// What the committed body is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyKind {
    Text,
}

/// The private receipt committed after the body is durable: it binds the handle to one
/// session, one producing call, its status and trust, and the body's length and digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffloadReceipt {
    pub version: u32,
    pub handle: String,
    pub session_id: String,
    pub tool_use_id: String,
    pub tool_name: String,
    pub body_kind: BodyKind,
    /// The producing call's own error classification (not the lookup's).
    pub is_error: bool,
    /// The producing call raised the context taint.
    pub tainted: bool,
    pub byte_len: u64,
    pub sha256: String,
    /// The session incarnation (authority epoch) that issued it.
    pub incarnation: String,
    /// Size of the integrity chunks the body is verified in, one page at a time.
    pub chunk_bytes: u64,
    /// SHA-256 of each chunk, in order.
    pub chunks: Vec<String>,
}

impl OffloadReceipt {
    pub fn new(
        handle: &OffloadHandle,
        session_id: &str,
        incarnation: &str,
        request: &OffloadRequest<'_>,
        sha256: String,
        chunks: Vec<String>,
    ) -> Self {
        Self {
            version: RECEIPT_VERSION,
            handle: handle.as_str().to_owned(),
            session_id: session_id.to_owned(),
            incarnation: incarnation.to_owned(),
            chunk_bytes: OFFLOAD_CHUNK_BYTES,
            chunks,
            tool_use_id: request.tool_use_id.to_owned(),
            tool_name: request.tool_name.to_owned(),
            body_kind: BodyKind::Text,
            is_error: request.is_error,
            tainted: result_taints_context(request.tool_name, request.is_error),
            byte_len: request.body.len() as u64,
            sha256,
        }
    }

    pub fn supported(&self) -> bool {
        self.version == RECEIPT_VERSION
    }
}

/// One oversized original handed to a store.
#[derive(Debug, Clone, Copy)]
pub struct OffloadRequest<'a> {
    pub tool_use_id: &'a str,
    pub tool_name: &'a str,
    pub is_error: bool,
    pub body: &'a str,
}

/// One authorized, integrity-checked page of a stored original.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffloadPage {
    pub range: Range<u64>,
    pub total_len: u64,
    pub text: String,
    pub is_error: bool,
    pub tainted: bool,
    pub sha256: String,
}

/// Why a read returned no bytes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OffloadReadError {
    /// Malformed, unknown, foreign, revoked or unauthorized: one answer for all of them.
    #[error("the tool-output reference is not available to this session")]
    Denied,
    #[error("the stored tool output failed its integrity check and was not returned")]
    Integrity,
    #[error("{0}")]
    Range(String),
    #[error("the tool-output store could not be read")]
    Io,
}

/// The deterministic marked prefix model-visible instead of an oversized body.
pub fn excerpt(body: &str, handle: &OffloadHandle, threshold: usize) -> String {
    let prefix = utf8_prefix(body, EXCERPT_PREFIX_BYTES.min(threshold));
    format!(
        "[output truncated: the first {} of {} bytes follow; the full output is stored under \
         reference {}; call {READ_TOOL_NAME} with that reference to read it in pages]\n{prefix}",
        prefix.len(),
        body.len(),
        handle.as_str(),
    )
}

fn utf8_prefix(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The length of one page within `window`, which starts at the requested offset and holds up to
/// one byte more than `max_bytes` (or the rest of the output). The page never splits a
/// character, and the offset itself must lie on a character boundary.
pub fn page_len(window: &[u8], max_bytes: usize) -> Result<usize, OffloadReadError> {
    let max = max_bytes.min(READ_PAGE_MAX_BYTES);
    let continuation = |b: u8| b & 0xC0 == 0x80;
    if window.first().is_none_or(|b| continuation(*b)) {
        return Err(OffloadReadError::Range(
            "offset is outside the stored output or not on a character boundary \
             (use the next_offset of the previous page)"
                .to_owned(),
        ));
    }
    let mut end = window.len().min(max);
    if window.len() > max {
        while end > 0 && continuation(window[end]) {
            end -= 1;
        }
    }
    if end == 0 {
        return Err(OffloadReadError::Range(
            "length is smaller than the next character".to_owned(),
        ));
    }
    Ok(end)
}

/// A page as the model sees it: one header line, then exactly the page's bytes.
pub fn render_page(handle: &OffloadHandle, page: &OffloadPage) -> String {
    let next = if page.range.end < page.total_len {
        format!("next_offset {}", page.range.end)
    } else {
        "end of output".to_owned()
    };
    format!(
        "[tool output page: reference {} bytes {}..{} of {}; {next}; original result: {}; \
         trust: {}; sha256 {}]\n{}",
        handle.as_str(),
        page.range.start,
        page.range.end,
        page.total_len,
        if page.is_error { "error" } else { "ok" },
        if page.tainted { "tainted" } else { "ordinary" },
        page.sha256,
        page.text,
    )
}

/// A parsed `ReadToolOutput` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRequest {
    pub reference: String,
    pub offset: u64,
    pub length: usize,
}

impl ReadRequest {
    pub fn parse(input: &serde_json::Value) -> Result<Self, String> {
        let reference = input
            .get("reference")
            .and_then(|v| v.as_str())
            .ok_or("`reference` is required and must be a string")?
            .to_owned();
        let offset = match input.get("offset") {
            None | Some(serde_json::Value::Null) => 0,
            Some(v) => v
                .as_u64()
                .ok_or("`offset` must be a non-negative integer")?,
        };
        let length = match input.get("length") {
            None | Some(serde_json::Value::Null) => READ_PAGE_MAX_BYTES,
            Some(v) => v
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or("`length` must be a positive integer")?
                .min(READ_PAGE_MAX_BYTES as u64) as usize,
        };
        Ok(Self {
            reference,
            offset,
            length,
        })
    }
}

/// The model-facing definition of the read-back tool.
pub fn read_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: READ_TOOL_NAME.to_owned(),
        description: "Read a stored oversized tool output by the reference given in its \
                      truncation marker, one bounded page at a time. Pass the previous page's \
                      next_offset to continue."
            .to_owned(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "reference": {
                    "type": "string",
                    "description": "The reference from the truncation marker"
                },
                "offset": {
                    "type": "integer",
                    "description": "Byte offset to start at (default 0)"
                },
                "length": {
                    "type": "integer",
                    "description": format!("Maximum bytes of output to return (at most {READ_PAGE_MAX_BYTES})")
                }
            },
            "required": ["reference"]
        }),
        parallel_safe: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle() -> OffloadHandle {
        OffloadHandle::from_random([0xab; 16])
    }

    #[test]
    fn a_handle_round_trips_and_only_the_exact_spelling_parses() {
        let h = handle();
        assert_eq!(OffloadHandle::parse(h.as_str()), Some(h.clone()));
        for bad in [
            "",
            "tout1-",
            "tout2-abababababababababababababababab",
            "tout1-ABABABABABABABABABABABABABABABAB",
            "tout1-abababababababababababababababab0",
            "/tmp/tout1-abababababababababababababababab",
        ] {
            assert_eq!(OffloadHandle::parse(bad), None, "{bad}");
        }
        let text = format!("see {} and {}.", h.as_str(), h.as_str());
        assert_eq!(handles_in(&text), vec![h.clone(), h]);
    }

    #[test]
    fn the_excerpt_is_a_marked_char_safe_prefix_never_the_whole_body() {
        let body = "é".repeat(2000);
        let text = excerpt(&body, &handle(), 4096);
        assert!(text.starts_with("[output truncated:"));
        assert!(text.contains(handle().as_str()));
        assert!(text.contains("of 4000 bytes"));
        let prefix = text.split_once('\n').unwrap().1;
        assert_eq!(prefix.len(), 1024);
        assert!(body.starts_with(prefix));
        let small = excerpt(&body, &handle(), 300);
        assert_eq!(small.split_once('\n').unwrap().1.len(), 300);
    }

    #[test]
    fn pages_never_split_a_character_and_cover_the_body_exactly() {
        let body = "aé€😀 line\n".repeat(5000);
        let bytes = body.as_bytes();
        let mut offset = 0;
        let mut rebuilt = Vec::new();
        while offset < bytes.len() {
            let window = &bytes[offset..bytes.len().min(offset + 1001)];
            let len = page_len(window, 1000).unwrap();
            assert!(len <= 1000);
            rebuilt.extend_from_slice(&window[..len]);
            offset += len;
        }
        assert_eq!(rebuilt, bytes);
        assert!(page_len(&bytes[2..8], 5).is_err(), "inside a character");
        assert!(page_len(&[], 5).is_err(), "past the end");
        assert!(
            page_len("😀".as_bytes(), 3).is_err(),
            "no whole character fits"
        );
    }

    #[test]
    fn a_progress_line_is_bounded_and_credential_screened() {
        assert_eq!(progress_line("ordinary"), "ordinary");
        let long = "é".repeat(600);
        let shown = progress_line(&long);
        assert!(shown.len() < 700 && shown.contains("line cut"));
        assert!(progress_line("key AKIAABCDEFGHIJKLMNOP").contains("withheld"));
    }

    #[test]
    fn a_read_request_is_bounded_and_validated() {
        let parsed =
            ReadRequest::parse(&serde_json::json!({"reference": "r", "length": 10_000_000}))
                .unwrap();
        assert_eq!((parsed.offset, parsed.length), (0, READ_PAGE_MAX_BYTES));
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"reference": 3}),
            serde_json::json!({"reference": "r", "offset": -1}),
            serde_json::json!({"reference": "r", "length": 0}),
        ] {
            assert!(ReadRequest::parse(&bad).is_err(), "{bad}");
        }
        const { assert!(READ_PAGE_MAX_BYTES + 1024 <= READ_PAGE_ENCODED_CAP) };
    }
}
