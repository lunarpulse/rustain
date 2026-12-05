//! Read-only projection of one session's usage ledger and local trace file (story 23-8,
//! AC4/AC5).
//!
//! Opens only the two selected files through [`super::record_authority`] (no creation, no
//! repair, no lock on ledger writers), snapshots each file's initial length, validates every
//! row against a closed schema and keeps only the AC5 projections in source order. Counts are
//! copied as stored: a missing optional count stays missing, and a row without provenance is
//! `legacy`, never promoted to observed. Errors are fixed strings: no paths, ids, parser text
//! or row content.

use serde::{Deserialize, Deserializer, Serialize};

use super::local_trace::parse_trace_row;
use super::record_authority::{self as authority, Fault, Source};
use crate::domain::models::local_trace::ProviderSpan;

/// AC5 bundle, version 1.
#[derive(Debug, Serialize)]
pub struct ExportBundleV1 {
    pub v: u8,
    pub usage: Vec<PublicUsage>,
    pub spans: Vec<ProviderSpan>,
}

/// How a usage row's counters were established, as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PublicProvenance {
    Observed,
    Unknown,
    /// The row carries no provenance marker (pre-eval-3).
    Legacy,
}

/// One projected usage row (AC5 `usage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicUsage {
    pub timestamp_ms: i64,
    pub provenance: PublicProvenance,
    pub tokens_in: u32,
    pub tokens_out: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredProvenance {
    Observed,
    Unknown,
}

/// A present `provenance` must be a known string; `null` is not a marker.
fn provenance<'de, D: Deserializer<'de>>(d: D) -> Result<Option<StoredProvenance>, D::Error> {
    StoredProvenance::deserialize(d).map(Some)
}

/// A JSON object and nothing else. Derived struct decoders also accept positional arrays, so
/// the shape is fixed here, at the deserializer, by asking for a map: whitespace anywhere is
/// ordinary JSON, no re-serialization or byte comparison is involved, and the derive still
/// rejects duplicate recognised keys.
struct MapOnly<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MapOnly<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visit<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Visit<T> {
            type Value = MapOnly<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(MapOnly)
            }
        }
        d.deserialize_map(Visit(std::marker::PhantomData))
    }
}

/// The recognised keys of a ledger row. Duplicate recognised keys fail the derive; unknown keys
/// (model, tier, ...) are skipped unread and never retained.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredRow {
    timestamp_ms: i64,
    session_id: String,
    #[serde(default, deserialize_with = "provenance")]
    provenance: Option<StoredProvenance>,
    usage: MapOnly<StoredCounts>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredCounts {
    tokens_in: u32,
    tokens_out: u32,
    // The ledger writes absent optional counts as `null`; both forms mean missing.
    #[serde(default)]
    cache_read_tokens: Option<u32>,
    #[serde(default)]
    cache_creation_tokens: Option<u32>,
    #[serde(default)]
    reasoning_tokens: Option<u32>,
}

/// Project one stored usage row of session `id`.
fn parse_usage_row(line: &[u8], id: &str) -> Result<PublicUsage, Fault> {
    // Row and nested `usage` are both objects only (positional arrays are refused).
    let MapOnly(row) =
        serde_json::from_slice::<MapOnly<StoredRow>>(line).map_err(|_| Fault::Corrupt)?;
    let MapOnly(counts) = row.usage;
    if row.session_id != id {
        return Err(Fault::Corrupt);
    }
    // Positive, and the nanosecond form (`ms * 1_000_000`) must fit u64.
    let nanos_fit = u64::try_from(row.timestamp_ms)
        .ok()
        .filter(|ms| *ms > 0)
        .and_then(|ms| ms.checked_mul(1_000_000));
    if nanos_fit.is_none() {
        return Err(Fault::Corrupt);
    }
    Ok(PublicUsage {
        timestamp_ms: row.timestamp_ms,
        provenance: match row.provenance {
            Some(StoredProvenance::Observed) => PublicProvenance::Observed,
            Some(StoredProvenance::Unknown) => PublicProvenance::Unknown,
            None => PublicProvenance::Legacy,
        },
        tokens_in: counts.tokens_in,
        tokens_out: counts.tokens_out,
        cache_read_tokens: counts.cache_read_tokens,
        cache_creation_tokens: counts.cache_creation_tokens,
        reasoning_tokens: counts.reasoning_tokens,
    })
}

fn describe(fault: Fault) -> &'static str {
    match fault {
        Fault::Unavailable => "session records could not be read",
        Fault::Unsafe => "session records failed a safety check",
        Fault::Corrupt => "session records are invalid",
        Fault::TooLarge => "session records exceed the export limits",
        Fault::Busy => "session records are busy; retry",
        Fault::Full => "session records are invalid",
        Fault::Unsupported => "private session records are unsupported on this platform",
    }
}

/// Read the selected session's usage and trace snapshots. A missing file is an empty signal;
/// an unsafe, unreadable, oversized or malformed one is an error. Both signals may come back
/// empty: that decision, and the sink, belong to the caller.
pub fn read_session_export(id: &str) -> Result<ExportBundleV1, &'static str> {
    read_bundle(id, authority::read_rows)
}

type Reader = fn(Source, &str, &mut dyn FnMut(&[u8]) -> Result<(), Fault>) -> Result<(), Fault>;

fn read_bundle(id: &str, read: Reader) -> Result<ExportBundleV1, &'static str> {
    if !authority::valid_key(id) {
        return Err("invalid session id");
    }
    let mut usage = Vec::new();
    read(Source::Usage, id, &mut |line| {
        usage.push(parse_usage_row(line, id)?);
        Ok(())
    })
    .map_err(describe)?;
    let mut spans = Vec::new();
    read(Source::Trace, id, &mut |line| {
        spans.push(parse_trace_row(line)?);
        Ok(())
    })
    .map_err(describe)?;
    Ok(ExportBundleV1 { v: 1, usage, spans })
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const SENTINEL: &str = "SENTINEL-PROMPT-TEXT";

    fn ledger_row(extra: &str, usage: &str) -> String {
        format!(
            r#"{{"timestampMs":1700000000123,"sessionId":"s1","conversationId":"c","providerId":"p","model":"{SENTINEL}","tier":"fast","stepKind":null,"escalationReason":"none"{extra},"usage":{{"tokensIn":7,"tokensOut":2,"parentCtx":0{usage}}}}}"#
        )
    }

    fn parse(line: &str) -> Result<PublicUsage, Fault> {
        parse_usage_row(line.as_bytes(), "s1")
    }

    #[test]
    fn counts_are_copied_as_stored_and_missing_stays_missing() {
        let bare = parse(&ledger_row("", "")).unwrap();
        assert_eq!(bare.provenance, PublicProvenance::Legacy);
        assert_eq!((bare.tokens_in, bare.tokens_out), (7, 2));
        assert_eq!(
            (
                bare.cache_read_tokens,
                bare.cache_creation_tokens,
                bare.reasoning_tokens
            ),
            (None, None, None)
        );

        let nulls = parse(&ledger_row(
            "",
            r#","cacheCreationTokens":null,"cacheReadTokens":null,"reasoningTokens":null"#,
        ))
        .unwrap();
        assert_eq!(nulls, bare);

        let zero = parse(&ledger_row(
            r#","provenance":"unknown""#,
            r#","cacheReadTokens":0,"reasoningTokens":5"#,
        ))
        .unwrap();
        assert_eq!(zero.provenance, PublicProvenance::Unknown);
        assert_eq!(zero.cache_read_tokens, Some(0));
        assert_eq!(zero.cache_creation_tokens, None);
        assert_eq!(zero.reasoning_tokens, Some(5));

        let observed = parse(&ledger_row(r#","provenance":"observed""#, "")).unwrap();
        assert_eq!(observed.provenance, PublicProvenance::Observed);
    }

    #[test]
    fn the_public_projection_names_exactly_the_ac5_keys_and_no_ignored_value() {
        let usage = parse(&ledger_row(
            r#","provenance":"observed""#,
            r#","cacheReadTokens":0,"cacheCreationTokens":3"#,
        ))
        .unwrap();
        let json = serde_json::to_string(&ExportBundleV1 {
            v: 1,
            usage: vec![usage],
            spans: Vec::new(),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"v":1,"usage":[{"timestampMs":1700000000123,"provenance":"observed","tokensIn":7,"tokensOut":2,"cacheReadTokens":0,"cacheCreationTokens":3}],"spans":[]}"#
        );
        assert!(!json.contains(SENTINEL));
    }

    #[test]
    fn a_malformed_row_is_one_static_fault_without_parser_text() {
        let good = ledger_row("", "");
        let bad = [
            String::new(),
            "[1,2]".to_owned(),
            "null".to_owned(),
            good.replace("\"sessionId\":\"s1\"", "\"sessionId\":\"other\""),
            good.replace(
                "\"sessionId\":\"s1\"",
                "\"sessionId\":\"s1\",\"sessionId\":\"s1\"",
            ),
            good.replace("\"tokensIn\":7", "\"tokensIn\":7,\"tokensIn\":7"),
            good.replace("\"tokensIn\":7", "\"tokensIn\":-1"),
            good.replace("\"tokensIn\":7", "\"tokensIn\":7.5"),
            good.replace("\"tokensIn\":7", "\"tokensIn\":4294967296"),
            // nested usage must be an object: positional array, null, scalar
            good.replace(
                r#""usage":{"tokensIn":7,"tokensOut":2,"parentCtx":0}"#,
                r#""usage":[7,2,0]"#,
            ),
            good.replace(
                r#""usage":{"tokensIn":7,"tokensOut":2,"parentCtx":0}"#,
                r#""usage":null"#,
            ),
            good.replace(
                r#""usage":{"tokensIn":7,"tokensOut":2,"parentCtx":0}"#,
                r#""usage":7"#,
            ),
            // duplicate nested count fields, duplicate optional counts
            ledger_row("", r#","cacheReadTokens":1,"cacheReadTokens":1"#),
            ledger_row("", r#","reasoningTokens":null,"reasoningTokens":1"#),
            good.replace("1700000000123", "0"),
            good.replace("1700000000123", "-5"),
            good.replace("1700000000123", "1.5"),
            // ms * 1_000_000 overflows u64
            good.replace("1700000000123", "18446744073710"),
            ledger_row(r#","provenance":"bogus""#, ""),
            ledger_row(r#","provenance":null"#, ""),
            ledger_row(r#","provenance":"observed","provenance":"observed""#, ""),
            good.replace("\"usage\":{", "\"usageX\":{"),
            format!("{good} trailing"),
        ];
        for line in bad {
            assert_eq!(parse(&line).err(), Some(Fault::Corrupt), "{line}");
        }
        for fault in [
            Fault::Unavailable,
            Fault::Unsafe,
            Fault::Corrupt,
            Fault::TooLarge,
            Fault::Busy,
            Fault::Full,
            Fault::Unsupported,
        ] {
            assert!(!describe(fault).contains(SENTINEL));
        }
    }

    #[test]
    fn ordinary_whitespace_is_valid_and_the_projection_is_unchanged() {
        let compact = parse(&ledger_row(
            r#","provenance":"observed""#,
            r#","reasoningTokens":5"#,
        ))
        .unwrap();
        let spaced = format!(
            " \t{{ \"timestampMs\" : 1700000000123 , \"sessionId\" : \"s1\" , \"provenance\" : \"observed\" ,\
             \"model\" : \"{SENTINEL}\" , \"usage\" : {{ \"tokensIn\" : 7 , \"tokensOut\" : 2 ,\
             \"reasoningTokens\" : 5 , \"parentCtx\" : 0 }} }} \r"
        );
        assert_eq!(parse(&spaced).unwrap(), compact);
    }

    fn span_row(outcome: &str) -> String {
        format!(
            r#"{{"v":1,"name":"rustain.provider.stream_completion","traceId":"0123456789abcdef0123456789abcdef","spanId":"0123456789abcdef","startUnixNano":"1700000000000000000","endUnixNano":"1700000000500000000","outcome":"{outcome}"}}"#
        )
    }

    #[test]
    fn a_snapshot_keeps_projections_in_source_order_and_missing_signals_are_empty() {
        // Drive `read_bundle` with an in-memory store: no filesystem, no environment.
        fn store(
            source: Source,
            id: &str,
            f: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
        ) -> Result<(), Fault> {
            assert_eq!(id, "s1");
            match source {
                Source::Usage => {
                    f(ledger_row(r#","provenance":"observed""#, "").as_bytes())?;
                    f(ledger_row("", "").as_bytes())
                }
                Source::Trace => {
                    f(span_row("ok").as_bytes())?;
                    f(span_row("cancelled").as_bytes())
                }
            }
        }
        let bundle = read_bundle("s1", store).unwrap();
        assert_eq!(bundle.v, 1);
        assert_eq!(bundle.usage.len(), 2);
        assert_eq!(bundle.usage[0].provenance, PublicProvenance::Observed);
        assert_eq!(bundle.usage[1].provenance, PublicProvenance::Legacy);
        assert_eq!(bundle.spans.len(), 2);

        fn nothing(
            _: Source,
            _: &str,
            _: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
        ) -> Result<(), Fault> {
            Ok(())
        }
        let empty = read_bundle("s1", nothing).unwrap();
        assert!(empty.usage.is_empty() && empty.spans.is_empty());

        fn refuse(
            _: Source,
            _: &str,
            _: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
        ) -> Result<(), Fault> {
            Err(Fault::Unsafe)
        }
        assert_eq!(
            read_bundle("s1", refuse).err(),
            Some("session records failed a safety check")
        );
        assert_eq!(
            read_bundle("../x", nothing).err(),
            Some("invalid session id")
        );
    }

    #[test]
    fn a_real_store_round_trips_mixed_usage_only_and_trace_only_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().canonicalize().unwrap().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        let usage = data.join("usage");
        std::fs::create_dir(&usage).unwrap();
        std::fs::set_permissions(&usage, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = usage.join("s1.jsonl");
        std::fs::write(&file, format!("{}\n", ledger_row("", ""))).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let collect = |source: Source| -> Result<usize, Fault> {
            let mut n = 0;
            authority::read_rows_in(&data, source, "s1", &mut |_| {
                n += 1;
                Ok(())
            })?;
            Ok(n)
        };
        // Usage-only: the trace signal is empty because its directory does not exist.
        assert_eq!(collect(Source::Usage), Ok(1));
        assert_eq!(collect(Source::Trace), Ok(0));
        // A torn usage tail is rejected, not repaired.
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend_from_slice(b"{\"timestampMs\"");
        std::fs::write(&file, &bytes).unwrap();
        assert_eq!(collect(Source::Usage), Err(Fault::Corrupt));
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }
}
