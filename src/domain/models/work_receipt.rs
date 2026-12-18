//! Signed work receipts (Story 24.4, ADR-24-4-01): the byte contract of an exported task record.
//!
//! A receipt is the exact stored v1 frames of one ended task (`begin` … `end`, each LF-ended)
//! followed by one `seal` line. The seal commits the digest of the `end` line (and through its
//! `prev` links, every frame before it) and carries the Ed25519 public key and signature of the
//! node that exported it. This module owns the pure parts: the strict reader that turns a file
//! into a verdict-ready analysis, the canonical seal serialization and the signed transcript
//! (the preimage). Signing and checking the signature belong to the RAP identity adapter; nothing
//! here performs I/O or reads a key.
//!
//! The reader never echoes file content into an error: diagnostics are fixed text and line numbers.

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value};

use super::work_record::{
    self as wr, Body, EndOutcome, FRAME_MAX_BYTES, Gap, H16, H32, ReadError, TASK_MAX_FRAMES,
    Totals, line_digest,
};

/// Everything signed starts with this domain, then the version byte of the transcript.
pub const RECEIPT_DOMAIN: &[u8] = b"rustain.workrecord.";
/// Version byte of the signed transcript (`v1` receipts).
pub const RECEIPT_TRANSCRIPT_VERSION: u8 = 1;
/// A receipt is at most the original per-task frames plus one seal.
pub const RECEIPT_MAX_FRAMES: usize = TASK_MAX_FRAMES as usize + 1;
/// The bytes a receipt can have; a reader never takes more than this plus one.
pub const RECEIPT_MAX_BYTES: usize = RECEIPT_MAX_FRAMES * FRAME_MAX_BYTES;

/// The bytes that are signed: `domain || [version] || u64be(len(S)) || S`, where `S` is the
/// canonical compact sorted-key JSON of the whole seal with `signature: null`.
pub fn preimage(canonical_unsigned_seal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RECEIPT_DOMAIN.len() + 9 + canonical_unsigned_seal.len());
    out.extend_from_slice(RECEIPT_DOMAIN);
    out.push(RECEIPT_TRANSCRIPT_VERSION);
    out.extend_from_slice(&(canonical_unsigned_seal.len() as u64).to_be_bytes());
    out.extend_from_slice(canonical_unsigned_seal);
    out
}

/// The seal's fields as signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealFields {
    pub task: H16,
    pub seq: u32,
    pub at_ms: i64,
    /// Digest of the `end` line: both `prev` and `head` of the seal.
    pub head: H32,
    /// The signer's 32-byte public key as 64 lowercase hex digits.
    pub signer: String,
}

impl SealFields {
    /// The canonical compact sorted-key serialization (no newline). `signature` is `None` for the
    /// signed form (`null`) and the 128 hex digits for the published one.
    pub fn canonical(&self, signature: Option<&str>) -> Vec<u8> {
        let signature = signature.map_or_else(|| "null".to_owned(), |s| format!("\"{s}\""));
        format!(
            "{{\"alg\":\"sha256\",\"at_ms\":{},\"head\":\"{}\",\"kind\":\"seal\",\"prev\":\"{}\",\"seq\":{},\"signature\":{},\"signer\":\"{}\",\"task\":\"{}\",\"v\":{}}}",
            self.at_ms,
            self.head.as_str(),
            self.head.as_str(),
            self.seq,
            signature,
            self.signer,
            self.task.as_str(),
            wr::FORMAT_VERSION,
        )
        .into_bytes()
    }
}

/// Why a file is not a receipt, an unsealed record or an exportable record. Fixed text only.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Reject {
    #[error("the file is larger than a receipt can be")]
    TooLarge,
    #[error("the file is empty")]
    Empty,
    #[error("the file does not end with a complete line (torn tail)")]
    Torn,
    #[error("unsupported format: a newer version or an algorithm this build does not know")]
    Unsupported,
    #[error("malformed at line {line}: {what}")]
    Malformed { line: usize, what: &'static str },
    #[error("a frame does not follow from the bytes of the frame before it")]
    ChainBroken,
    #[error("the seal is not the canonical serialization of its own fields")]
    NoncanonicalSeal,
    #[error("the record is still open: it has no end")]
    Open,
    #[error("the record already carries a seal")]
    AlreadySealed,
    #[error("the record belongs to another task than its name")]
    WrongTask,
}

impl Reject {
    /// A stable machine word for the verdict line.
    pub fn word(&self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Empty | Self::Malformed { .. } => "malformed",
            Self::Torn => "torn",
            Self::Unsupported => "unsupported",
            Self::ChainBroken => "chain_broken",
            Self::NoncanonicalSeal => "noncanonical_seal",
            Self::Open => "open",
            Self::AlreadySealed => "already_sealed",
            Self::WrongTask => "wrong_task",
        }
    }
}

/// What the end of the task recorded, reported as recorded and never upgraded by a signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    pub task: H16,
    /// Digest of the `end` line.
    pub head: H32,
    pub outcome: EndOutcome,
    pub complete: bool,
    pub gaps: Vec<Gap>,
    pub totals: Totals,
}

/// A record read strictly, ready for a verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Analysis {
    /// A valid v1 record with no seal. `facts` is `None` while the task is open.
    Unsigned { facts: Option<Facts> },
    /// A valid v1 record followed by one canonical, structurally complete seal. The signature is
    /// not checked yet.
    Sealed {
        facts: Facts,
        signer: [u8; 32],
        signature: [u8; 64],
        /// `S`: the canonical seal with `signature: null`, the bytes the preimage commits.
        unsigned_seal: Vec<u8>,
    },
}

/// A strict JSON value: an object with a repeated key, at any depth, is an error.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Value;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
                Ok(Value::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
                Ok(Value::Number(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
                Ok(Value::Number(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
                Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
            }
            fn visit_str<E>(self, v: &str) -> Result<Value, E> {
                Ok(Value::String(v.to_owned()))
            }
            fn visit_string<E>(self, v: String) -> Result<Value, E> {
                Ok(Value::String(v))
            }
            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_none<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut items = Vec::new();
                while let Some(Strict(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Value::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
                let mut out = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let Strict(value) = map.next_value()?;
                    if out.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate key"));
                    }
                }
                Ok(Value::Object(out))
            }
        }
        deserializer.deserialize_any(V).map(Strict)
    }
}

/// Parse one frame line, refusing a repeated key anywhere in it.
fn strict_line(line: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Strict>(line).ok().map(|s| s.0)
}

fn malformed(line: usize, what: &'static str) -> Reject {
    Reject::Malformed { line, what }
}

/// A byte image split into its LF-terminated lines, with every bound checked and every line
/// parsed strictly. Nothing here looks at what a line means.
struct Lines<'a> {
    lines: Vec<&'a [u8]>,
    values: Vec<Value>,
}

/// The lines of `body` (no trailing LF), refusing at the first line past
/// [`RECEIPT_MAX_FRAMES`]: a newline-heavy input is never collected whole. `visited` counts the
/// lines looked at (a test seam for that bound).
fn bounded_lines<'a>(body: &'a [u8], visited: &mut usize) -> Result<Vec<&'a [u8]>, Reject> {
    let mut lines = Vec::new();
    for line in body.split(|b| *b == b'\n') {
        *visited += 1;
        if lines.len() == RECEIPT_MAX_FRAMES {
            return Err(Reject::TooLarge);
        }
        lines.push(line);
    }
    Ok(lines)
}

fn split_lines(bytes: &[u8]) -> Result<Lines<'_>, Reject> {
    if bytes.len() > RECEIPT_MAX_BYTES {
        return Err(Reject::TooLarge);
    }
    if bytes.is_empty() {
        return Err(Reject::Empty);
    }
    if !bytes.ends_with(b"\n") {
        return Err(Reject::Torn);
    }
    let mut visited = 0usize;
    let lines = bounded_lines(&bytes[..bytes.len() - 1], &mut visited)?;
    let mut values = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        if line.len() + 1 > FRAME_MAX_BYTES {
            return Err(malformed(index + 1, "a frame is over the byte limit"));
        }
        let value = strict_line(line)
            .ok_or(malformed(index + 1, "not one JSON object with unique keys"))?;
        if !value.is_object() {
            return Err(malformed(index + 1, "a frame is not a JSON object"));
        }
        values.push(value);
    }
    Ok(Lines { lines, values })
}

fn kind_is_seal(value: &Value) -> bool {
    value.get("kind").and_then(Value::as_str) == Some("seal")
}

fn read_prefix(prefix: &[u8]) -> Result<wr::Record, Reject> {
    wr::read(prefix).map_err(|e| match e {
        ReadError::Unsupported(_) => Reject::Unsupported,
        ReadError::ChainBroken { .. } => Reject::ChainBroken,
        ReadError::Corrupt { line, .. } => malformed(line, "not a valid v1 frame"),
    })
}

fn facts_of(record: &wr::Record, last_line: &[u8]) -> Option<Facts> {
    let end = record.end()?;
    Some(Facts {
        task: record.task()?.clone(),
        head: H32::new(line_digest(last_line))?,
        outcome: end.outcome,
        complete: end.complete,
        gaps: end.gaps.clone(),
        totals: end.totals,
    })
}

/// A seal as written, every key required. The signature and signer may be `null` in a general
/// v1 record; a receipt requires both.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeal {
    v: u64,
    seq: u32,
    task: H16,
    at_ms: i64,
    kind: String,
    prev: H32,
    alg: String,
    head: H32,
    signature: Option<String>,
    signer: Option<String>,
}

fn hex_fixed<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    hex::decode(text).ok()?.try_into().ok()
}

/// Read a whole file strictly: unique keys, the 24.3 bounds, a valid chain, then either no seal
/// at all or exactly one final canonical seal.
///
/// A signature is **not** checked here; [`Analysis::Sealed`] hands the preimage inputs to the
/// identity adapter. A present but unusable seal is an error, never "unsigned".
pub fn analyze(bytes: &[u8]) -> Result<Analysis, Reject> {
    let Lines { lines, values } = split_lines(bytes)?;
    let count = lines.len();
    let sealed = values.last().is_some_and(kind_is_seal);
    let prefix_len = if sealed {
        bytes.len() - lines[count - 1].len() - 1
    } else {
        bytes.len()
    };
    let record = read_prefix(&bytes[..prefix_len])?;
    if let Some(what) = wr::first_bound_violation(&record) {
        return Err(malformed(count, what));
    }
    if record
        .frames
        .iter()
        .any(|f| matches!(f.body, Body::Seal(_)))
    {
        return Err(malformed(count, "more than one seal"));
    }
    if !sealed {
        let last = lines[count - 1];
        let facts = match record.status {
            wr::Status::Open => None,
            wr::Status::Ended(_) => {
                Some(facts_of(&record, last).ok_or(malformed(count, "no end in an ended record"))?)
            }
        };
        // An ended record whose last frame is not its end is already refused by the reader.
        return Ok(Analysis::Unsigned { facts });
    }
    let data = count - 1;
    let Some(last_data) = record.frames.last() else {
        return Err(malformed(count, "a seal without a task"));
    };
    if !matches!(last_data.body, Body::End(_)) {
        return Err(malformed(count, "a seal without an end"));
    }
    let facts = facts_of(&record, lines[data - 1]).ok_or(malformed(count, "no end"))?;
    let seal_value = values[data].clone();
    let raw: RawSeal = serde_json::from_value(seal_value).map_err(|_| {
        // A newer version is a distinct, supported refusal, never a generic parse failure.
        match values[data].get("v").and_then(Value::as_u64) {
            Some(v) if v > u64::from(wr::FORMAT_VERSION) => Reject::Unsupported,
            _ => malformed(count, "not a v1 seal"),
        }
    })?;
    if raw.v != u64::from(wr::FORMAT_VERSION) {
        return Err(if raw.v > u64::from(wr::FORMAT_VERSION) {
            Reject::Unsupported
        } else {
            malformed(count, "unsupported frame version")
        });
    }
    if raw.kind != "seal" {
        return Err(malformed(count, "not a seal"));
    }
    if raw.alg != "sha256" {
        return Err(Reject::Unsupported);
    }
    let (Some(signature), Some(signer)) = (raw.signature.as_deref(), raw.signer.as_deref()) else {
        return Err(malformed(
            count,
            "the seal is not a complete signature seal",
        ));
    };
    let (Some(signature_bytes), Some(signer_bytes)) =
        (hex_fixed::<64>(signature), hex_fixed::<32>(signer))
    else {
        return Err(malformed(
            count,
            "the seal's signature or signer is not hex of the right length",
        ));
    };
    if raw.task != facts.task {
        return Err(malformed(count, "the seal names another task"));
    }
    if raw.seq as usize != data {
        return Err(malformed(count, "the seal's `seq` does not follow the end"));
    }
    if raw.at_ms != last_data.at_ms {
        return Err(malformed(count, "the seal's time is not the end's"));
    }
    if raw.prev != facts.head || raw.head != facts.head {
        return Err(Reject::ChainBroken);
    }
    let fields = SealFields {
        task: raw.task,
        seq: raw.seq,
        at_ms: raw.at_ms,
        head: raw.head,
        signer: signer.to_owned(),
    };
    // The received line itself must be the one canonical serialization of its own fields.
    if fields.canonical(Some(signature)) != lines[data] {
        return Err(Reject::NoncanonicalSeal);
    }
    Ok(Analysis::Sealed {
        unsigned_seal: fields.canonical(None),
        facts,
        signer: signer_bytes,
        signature: signature_bytes,
    })
}

/// A record that may be exported: ended, unsealed, valid, and the one named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exportable {
    pub facts: Facts,
    at_ms: i64,
    seq: u32,
}

impl Exportable {
    /// The seal's fields for a signer.
    pub fn seal_fields(&self, signer_public_key: &[u8; 32]) -> SealFields {
        SealFields {
            task: self.facts.task.clone(),
            seq: self.seq,
            at_ms: self.at_ms,
            head: self.facts.head.clone(),
            signer: hex::encode(signer_public_key),
        }
    }
}

/// Validate the exact snapshot taken for export, against the task its file name claims.
pub fn prepare_export(bytes: &[u8], file_task: &str) -> Result<Exportable, Reject> {
    match analyze(bytes)? {
        Analysis::Sealed { .. } => Err(Reject::AlreadySealed),
        Analysis::Unsigned { facts: None } => Err(Reject::Open),
        Analysis::Unsigned { facts: Some(facts) } => {
            if facts.task.as_str() != file_task {
                return Err(Reject::WrongTask);
            }
            let record = wr::read(bytes).map_err(|_| malformed(1, "not a valid v1 record"))?;
            let end = record.frames.last().ok_or(malformed(1, "no frames"))?;
            Ok(Exportable {
                at_ms: end.at_ms,
                seq: record.frames.len() as u32,
                facts,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P9: a newline-heavy input is refused at the first excess line, not after collecting it.
    #[test]
    fn a_newline_heavy_input_is_refused_at_the_first_excess_line() {
        let body = vec![b'\n'; RECEIPT_MAX_BYTES - 1];
        let mut visited = 0;
        assert_eq!(bounded_lines(&body, &mut visited), Err(Reject::TooLarge));
        assert_eq!(
            visited,
            RECEIPT_MAX_FRAMES + 1,
            "stopped at the first excess line"
        );
        assert_eq!(
            analyze(&vec![b'\n'; RECEIPT_MAX_BYTES]),
            Err(Reject::TooLarge)
        );
    }
}
