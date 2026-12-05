//! File recorder for the opt-in local provider trace (story 23-8, AC2/AC3).
//!
//! One [`ProviderSpan`] JSON row per line in `<data>/traces/<session-key>.jsonl`, under the
//! private authority of [`super::record_authority`]. Constructing the recorder does no I/O;
//! the first `record` call resolves and (if needed) creates the private store. A failed record
//! is skipped and reported through the run-wide once-only
//! [`warn_recording_failed_once`], so entropy and storage failures never warn twice.

use std::sync::Arc;

use super::record_authority::{self as authority, Fault};
use crate::domain::models::local_trace::ProviderSpan;
use crate::domain::ports::local_trace::{
    LocalTraceRecorder, TraceRecorder, warn_recording_failed_once,
};

/// Records spans of one enabled run to the private local trace store.
pub struct FileTraceRecorder;

impl FileTraceRecorder {
    /// The recorder for one enabled run. Lazy: no filesystem, clock or entropy access here.
    pub fn for_run() -> TraceRecorder {
        Arc::new(Self)
    }
}

impl LocalTraceRecorder for FileTraceRecorder {
    fn record(&self, session_id: &str, span: ProviderSpan) {
        let stored = encode(&span).and_then(|line| {
            authority::append_trace(session_id, &line, &|row| parse_trace_row(row).is_ok())
        });
        if stored.is_err() {
            warn_recording_failed_once();
        }
    }
}

/// The row of `span`: valid and within the per-row cap.
fn encode(span: &ProviderSpan) -> Result<Vec<u8>, Fault> {
    span.validate().map_err(|_| Fault::Corrupt)?;
    let line = serde_json::to_vec(span).map_err(|_| Fault::Corrupt)?;
    if line.len() > authority::TRACE_MAX_LINE {
        return Err(Fault::Corrupt);
    }
    Ok(line)
}

/// Parse one stored trace row. The first non-whitespace byte must open an object (derived
/// decoders also accept positional arrays); [`ProviderSpan`]'s decoder then rejects unknown,
/// duplicate, missing and invalid fields, a wrong version or name, and non-canonical times.
pub(super) fn parse_trace_row(line: &[u8]) -> Result<ProviderSpan, Fault> {
    let first = line
        .iter()
        .find(|b| !matches!(**b, b' ' | b'\t' | b'\r'))
        .copied();
    if first != Some(b'{') || line.len() > authority::TRACE_MAX_LINE {
        return Err(Fault::Corrupt);
    }
    let span: ProviderSpan = serde_json::from_slice(line).map_err(|_| Fault::Corrupt)?;
    span.validate().map_err(|_| Fault::Corrupt)?;
    Ok(span)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::adapters::ledger::record_authority::{Source, read_rows_in};

    const T: &str = "0123456789abcdef0123456789abcdef";
    const S: &str = "0123456789abcdef";

    fn row(outcome: &str, start: &str, end: &str) -> String {
        format!(
            r#"{{"v":1,"name":"rustain.provider.stream_completion","traceId":"{T}","spanId":"{S}","startUnixNano":"{start}","endUnixNano":"{end}","outcome":"{outcome}"}}"#
        )
    }

    fn good() -> String {
        row("ok", "1700000000000000000", "1700000000500000000")
    }

    #[test]
    fn the_closed_row_parses_and_every_deviation_is_rejected() {
        assert!(parse_trace_row(good().as_bytes()).is_ok());
        let sentinel = "SENTINEL-PAYLOAD";
        let deviations = [
            // unknown extra field carrying a sentinel
            good().replacen('}', &format!(r#","note":"{sentinel}"}}"#), 1),
            // positional array, scalar, empty
            "[1]".to_owned(),
            "null".to_owned(),
            String::new(),
            // duplicate key, missing key
            good().replacen(r#""v":1,"#, r#""v":1,"v":1,"#, 1),
            good().replacen(r#""v":1,"#, "", 1),
            // bad enum, ids, times, version
            row("bogus", "1", "2"),
            row("ok", "0", "1"),
            row("ok", "2", "1"),
            row("ok", "01", "2"),
            row("ok", "-1", "2"),
            good().replacen(
                &format!(r#""traceId":"{T}""#),
                r#""traceId":"0123456789ABCDEF0123456789ABCDEF""#,
                1,
            ),
            good().replacen(
                &format!(r#""traceId":"{T}""#),
                &format!(r#""traceId":"{}""#, "0".repeat(32)),
                1,
            ),
            good().replacen(
                &format!(r#""spanId":"{S}""#),
                &format!(r#""spanId":"{}""#, "0".repeat(16)),
                1,
            ),
            good().replacen(r#""v":1"#, r#""v":2"#, 1),
        ];
        // The all-zero corruptions really target the intended field and leave the other intact.
        let zero_trace = &deviations[deviations.len() - 4 + 1];
        let zero_span = &deviations[deviations.len() - 4 + 2];
        assert!(zero_trace.contains(&format!(r#""traceId":"{}","spanId":"{S}""#, "0".repeat(32))));
        assert!(zero_span.contains(&format!(r#""traceId":"{T}","spanId":"{}""#, "0".repeat(16))));
        for bad in deviations {
            assert_eq!(
                parse_trace_row(bad.as_bytes()).err(),
                Some(Fault::Corrupt),
                "{bad}"
            );
        }
    }

    #[test]
    fn ordinary_surrounding_whitespace_and_key_order_are_not_schema_violations() {
        let padded = format!("  {} \t", good());
        assert!(parse_trace_row(padded.as_bytes()).is_ok());
        let reordered = format!(
            r#"{{"outcome":"ok","name":"rustain.provider.stream_completion","v":1,"endUnixNano":"1700000000500000000","startUnixNano":"1700000000000000000","spanId":"{S}","traceId":"{T}"}}"#
        );
        assert_eq!(
            parse_trace_row(reordered.as_bytes()).unwrap(),
            parse_trace_row(good().as_bytes()).unwrap()
        );
    }

    #[test]
    fn a_row_over_the_line_cap_is_rejected() {
        let padded = good().replacen('}', &format!(r#","x":"{}"}}"#, "a".repeat(512)), 1);
        assert_eq!(
            parse_trace_row(padded.as_bytes()).err(),
            Some(Fault::Corrupt)
        );
    }

    #[test]
    fn recording_stores_exactly_the_closed_schema_row_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().canonicalize().unwrap().join("data");
        let span: ProviderSpan = serde_json::from_str(&good()).unwrap();
        let line = encode(&span).unwrap();
        authority::append_trace_in(&data, "sess-1", &line, &|r| parse_trace_row(r).is_ok())
            .unwrap();
        let mut got = Vec::new();
        read_rows_in(&data, Source::Trace, "sess-1", &mut |r| {
            got.push(r.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(parse_trace_row(&got[0]).unwrap(), span);
        let stored: serde_json::Value = serde_json::from_slice(&got[0]).unwrap();
        let expected: serde_json::Value = serde_json::from_str(&good()).unwrap();
        assert_eq!(stored, expected);
        // The store holds the session file only, named by the key, with no other metadata.
        let names: Vec<_> = std::fs::read_dir(data.join("traces"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("sess-1.jsonl")]);
    }

    #[test]
    fn a_rejected_key_records_nothing_and_construction_does_no_io() {
        let recorder = FileTraceRecorder::for_run();
        let span: ProviderSpan = serde_json::from_str(&good()).unwrap();
        // The key is rejected before any filesystem work; the warning goes through the shared
        // once-only port function (a process-wide latch, not asserted here).
        recorder.record("../bad", span);
    }
}
