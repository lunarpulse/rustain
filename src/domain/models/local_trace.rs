//! Story 23.8 — one measured provider operation, as stored in a private local
//! trace file and as exported (AC5 `span`).
//!
//! A [`ProviderSpan`] carries only what the AC5 contract allows: a fixed name,
//! two lower-case hex identifiers, two positive Unix-nanosecond instants and a
//! closed [`OperationOutcome`]. There is no free-form field, so no prompt,
//! model, provider or path can reach a sink through it.

use serde::de::{Deserializer, Error as _};
use serde::ser::{SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};

/// Fixed span name, independent of provider and model.
pub const PROVIDER_SPAN_NAME: &str = "rustain.provider.stream_completion";
/// Record version written into every span row.
pub const PROVIDER_SPAN_VERSION: u8 = 1;
/// Lower-case hex length of a trace ID (16 bytes).
pub const TRACE_ID_HEX_LEN: usize = 32;
/// Lower-case hex length of a span ID (8 bytes).
pub const SPAN_ID_HEX_LEN: usize = 16;

/// How one logical provider operation ended. Closed; the serde names are the
/// AC5 enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutcome {
    /// Normal terminal (`EndTurn`, `ToolUse` or `MaxTokens`).
    Ok,
    /// Open failure or a forwarded provider error.
    ProviderError,
    /// Cancellation, or a terminal `Cancelled`.
    Cancelled,
    /// Deadline interruption.
    Deadline,
    /// Stream ended without a genuine terminal.
    Incomplete,
    /// The admitted future was dropped before a result was measured.
    Aborted,
}

impl OperationOutcome {
    /// The AC5 string for this outcome.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::ProviderError => "provider_error",
            Self::Cancelled => "cancelled",
            Self::Deadline => "deadline",
            Self::Incomplete => "incomplete",
            Self::Aborted => "aborted",
        }
    }
}

/// One measured provider operation (AC5 `span`).
///
/// Fields are crate-visible so the exporter and recorder borrow them without
/// copying; construction goes through [`ProviderSpan::new`], and
/// [`ProviderSpan::validate`] is the single invariant check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSpan {
    pub(crate) trace_id: String,
    pub(crate) span_id: String,
    pub(crate) start_unix_nano: u64,
    pub(crate) end_unix_nano: u64,
    pub(crate) outcome: OperationOutcome,
}

impl ProviderSpan {
    /// Build a span from already-encoded lower-case hex IDs. Does not check
    /// them; call [`validate`](Self::validate).
    pub fn new(
        trace_id: String,
        span_id: String,
        start_unix_nano: u64,
        end_unix_nano: u64,
        outcome: OperationOutcome,
    ) -> Self {
        Self {
            trace_id,
            span_id,
            start_unix_nano,
            end_unix_nano,
            outcome,
        }
    }

    /// Build a span from raw ID bytes, hex-encoding them in lower case.
    pub fn from_id_bytes(
        trace_id: &[u8; 16],
        span_id: &[u8; 8],
        start_unix_nano: u64,
        end_unix_nano: u64,
        outcome: OperationOutcome,
    ) -> Self {
        Self::new(
            hex_lower(trace_id),
            hex_lower(span_id),
            start_unix_nano,
            end_unix_nano,
            outcome,
        )
    }

    /// Check every AC5 invariant. The error is a fixed string that never
    /// echoes a field value.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_nonzero_lower_hex(&self.trace_id, TRACE_ID_HEX_LEN) {
            return Err("invalid trace id");
        }
        if !is_nonzero_lower_hex(&self.span_id, SPAN_ID_HEX_LEN) {
            return Err("invalid span id");
        }
        if self.start_unix_nano == 0 {
            return Err("invalid start time");
        }
        if self.end_unix_nano < self.start_unix_nano {
            return Err("end time before start time");
        }
        Ok(())
    }

    /// Lower-case hex trace ID.
    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    /// Lower-case hex span ID.
    pub fn span_id(&self) -> &str {
        &self.span_id
    }

    /// Start, Unix nanoseconds.
    pub fn start_unix_nano(&self) -> u64 {
        self.start_unix_nano
    }

    /// End, Unix nanoseconds.
    pub fn end_unix_nano(&self) -> u64 {
        self.end_unix_nano
    }

    /// How the operation ended.
    pub fn outcome(&self) -> OperationOutcome {
        self.outcome
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

fn is_nonzero_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && value.bytes().any(|b| b != b'0')
}

/// Positive-or-zero unsigned decimal in canonical form: ASCII digits only, no
/// sign, no leading zero except the single digit `0`, fits `u64`.
pub fn parse_canonical_u64(value: &str) -> Option<u64> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() > 1 && bytes[0] == b'0' {
        return None;
    }
    value.parse().ok()
}

/// Serializes a `u64` as a decimal string without allocating.
struct DecimalString(u64);

impl Serialize for DecimalString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl Serialize for ProviderSpan {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("ProviderSpan", 7)?;
        state.serialize_field("v", &PROVIDER_SPAN_VERSION)?;
        state.serialize_field("name", PROVIDER_SPAN_NAME)?;
        state.serialize_field("traceId", &self.trace_id)?;
        state.serialize_field("spanId", &self.span_id)?;
        state.serialize_field("startUnixNano", &DecimalString(self.start_unix_nano))?;
        state.serialize_field("endUnixNano", &DecimalString(self.end_unix_nano))?;
        state.serialize_field("outcome", &self.outcome)?;
        state.end()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SpanWire {
    v: u8,
    name: String,
    trace_id: String,
    span_id: String,
    start_unix_nano: String,
    end_unix_nano: String,
    outcome: OperationOutcome,
}

impl<'de> Deserialize<'de> for ProviderSpan {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SpanWire::deserialize(deserializer)?;
        if wire.v != PROVIDER_SPAN_VERSION {
            return Err(D::Error::custom("unsupported span version"));
        }
        if wire.name != PROVIDER_SPAN_NAME {
            return Err(D::Error::custom("invalid span name"));
        }
        let start = parse_canonical_u64(&wire.start_unix_nano)
            .ok_or_else(|| D::Error::custom("invalid start time"))?;
        let end = parse_canonical_u64(&wire.end_unix_nano)
            .ok_or_else(|| D::Error::custom("invalid end time"))?;
        let span = ProviderSpan::new(wire.trace_id, wire.span_id, start, end, wire.outcome);
        span.validate().map_err(D::Error::custom)?;
        Ok(span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span() -> ProviderSpan {
        ProviderSpan::new(
            "0123456789abcdef0123456789abcdef".into(),
            "0123456789abcdef".into(),
            1_700_000_000_000_000_000,
            1_700_000_000_000_000_001,
            OperationOutcome::Ok,
        )
    }

    #[test]
    fn serializes_exact_ac5_fields_in_order() {
        let json = serde_json::to_string(&span()).unwrap();
        assert_eq!(
            json,
            "{\"v\":1,\"name\":\"rustain.provider.stream_completion\",\
             \"traceId\":\"0123456789abcdef0123456789abcdef\",\
             \"spanId\":\"0123456789abcdef\",\
             \"startUnixNano\":\"1700000000000000000\",\
             \"endUnixNano\":\"1700000000000000001\",\"outcome\":\"ok\"}"
        );
    }

    #[test]
    fn outcome_strings_are_the_closed_enum() {
        for (outcome, text) in [
            (OperationOutcome::Ok, "ok"),
            (OperationOutcome::ProviderError, "provider_error"),
            (OperationOutcome::Cancelled, "cancelled"),
            (OperationOutcome::Deadline, "deadline"),
            (OperationOutcome::Incomplete, "incomplete"),
            (OperationOutcome::Aborted, "aborted"),
        ] {
            assert_eq!(outcome.as_str(), text);
            assert_eq!(
                serde_json::to_string(&outcome).unwrap(),
                format!("\"{text}\"")
            );
        }
    }

    #[test]
    fn round_trips_through_serde() {
        let json = serde_json::to_string(&span()).unwrap();
        assert_eq!(serde_json::from_str::<ProviderSpan>(&json).unwrap(), span());
    }

    #[test]
    fn from_id_bytes_encodes_lower_case_hex() {
        let s = ProviderSpan::from_id_bytes(&[0xab; 16], &[0x01; 8], 5, 6, OperationOutcome::Ok);
        assert_eq!(s.trace_id(), "abababababababababababababababab");
        assert_eq!(s.span_id(), "0101010101010101");
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn validate_rejects_each_broken_invariant() {
        let mut s = span();
        s.trace_id = "0".repeat(32);
        assert!(s.validate().is_err());
        let mut s = span();
        s.trace_id = "0123456789ABCDEF0123456789abcdef".into();
        assert!(s.validate().is_err());
        let mut s = span();
        s.trace_id.pop();
        assert!(s.validate().is_err());
        let mut s = span();
        s.span_id = "0".repeat(16);
        assert!(s.validate().is_err());
        let mut s = span();
        s.span_id = "0123456789abcdeg".into();
        assert!(s.validate().is_err());
        let mut s = span();
        s.start_unix_nano = 0;
        assert!(s.validate().is_err());
        let mut s = span();
        s.end_unix_nano = s.start_unix_nano - 1;
        assert!(s.validate().is_err());
        let mut s = span();
        s.end_unix_nano = s.start_unix_nano;
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn deserialize_rejects_noncanonical_and_extra_fields() {
        let base = |start: &str, extra: &str, name: &str, v: u8| {
            format!(
                "{{\"v\":{v},\"name\":\"{name}\",\
                 \"traceId\":\"0123456789abcdef0123456789abcdef\",\
                 \"spanId\":\"0123456789abcdef\",\
                 \"startUnixNano\":\"{start}\",\"endUnixNano\":\"20\",\
                 \"outcome\":\"ok\"{extra}}}"
            )
        };
        let good = base("10", "", PROVIDER_SPAN_NAME, 1);
        assert!(serde_json::from_str::<ProviderSpan>(&good).is_ok());
        for bad in [
            base("010", "", PROVIDER_SPAN_NAME, 1),
            base("+10", "", PROVIDER_SPAN_NAME, 1),
            base("0", "", PROVIDER_SPAN_NAME, 1),
            base("18446744073709551616", "", PROVIDER_SPAN_NAME, 1),
            base("10", ",\"model\":\"x\"", PROVIDER_SPAN_NAME, 1),
            base("10", "", "other", 1),
            base("10", "", PROVIDER_SPAN_NAME, 2),
            good.replace(
                "\"outcome\":\"ok\"",
                "\"outcome\":\"ok\",\"outcome\":\"ok\"",
            ),
            good.replace("\"20\"", "20"),
        ] {
            assert!(serde_json::from_str::<ProviderSpan>(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn canonical_decimal_parser() {
        assert_eq!(parse_canonical_u64("0"), Some(0));
        assert_eq!(parse_canonical_u64("18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_canonical_u64(""), None);
        assert_eq!(parse_canonical_u64("00"), None);
        assert_eq!(parse_canonical_u64("-1"), None);
        assert_eq!(parse_canonical_u64("1e3"), None);
        assert_eq!(parse_canonical_u64("18446744073709551616"), None);
    }
}
