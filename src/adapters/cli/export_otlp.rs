//! OTLP/HTTP JSON sink for `rustain export --otlp-endpoint ORIGIN`
//! (Story 23.8 AC6; feature `otlp-http`).
//!
//! One selected HTTPS origin, logs first then traces, one sequential POST per
//! non-empty signal. No auth, proxy, cookies, redirects, compression, retries
//! or insecure TLS; trust is the platform/native roots the build already uses.
//! Every error is a fixed string: no remote text, URL, path or record content.

use std::fmt;
use std::time::Duration;

use serde::ser::{Error as _, SerializeSeq, SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::adapters::ledger::export_reader::{ExportBundleV1, PublicProvenance, PublicUsage};
use crate::domain::models::local_trace::{OperationOutcome, PROVIDER_SPAN_NAME, ProviderSpan};

const SCOPE: &str = "rustain.export";
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const WARNING: &str = "collector returned a warning";

/// A validated HTTPS origin: scheme, host, optional port, nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Origin {
    base: String,
}

impl Origin {
    /// `https://host[:port][/]` only. Rejects userinfo (including the empty
    /// `@` form), query, fragment, custom paths, backslashes, whitespace and
    /// every other scheme. Never echoes the input.
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix("https://")?;
        if rest
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'@' | b'?' | b'#' | b'\\' | b'%'))
        {
            return None;
        }
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.is_empty() || authority.contains('/') || authority.ends_with(':') {
            return None;
        }
        let (host_part, port) = if let Some(inner) = authority.strip_prefix('[') {
            let (host, tail) = inner.split_once(']')?;
            (
                host,
                tail.strip_prefix(':')
                    .or_else(|| tail.is_empty().then_some("")),
            )
        } else {
            match authority.split_once(':') {
                Some((h, p)) if !p.contains(':') => (h, Some(p)),
                Some(_) => return None,
                None => (authority, Some("")),
            }
        };
        let port = port?;
        if host_part.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let url = url::Url::parse(&format!("https://{authority}/")).ok()?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        Some(Self {
            base: url.origin().ascii_serialization(),
        })
    }

    fn endpoint(&self, signal: Signal) -> String {
        format!("{}{}", self.base, signal.path())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Logs,
    Traces,
}

impl Signal {
    fn path(self) -> &'static str {
        match self {
            Self::Logs => "/v1/logs",
            Self::Traces => "/v1/traces",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Traces => "traces",
        }
    }
}

/// Why one signal's request did not end in an accepted response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// Connection or TLS failure; the request never reached the collector.
    NotSent,
    /// Any non-200 status (redirects included): not acknowledged.
    Status,
    /// Timeout, mid-flight failure or an invalid reply: delivery unknown.
    Unknown,
    /// The collector reported positive rejected records.
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OtlpError {
    /// The projected rows could not be encoded as valid OTLP.
    Encode,
    /// A signal's encoded body exceeds the per-signal cap.
    TooLarge,
    /// The client or its runtime could not be created.
    Client,
    Send {
        signal: &'static str,
        failure: Failure,
        /// Logs were acknowledged before this failure (only for traces).
        logs_acknowledged: bool,
    },
}

impl fmt::Display for OtlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encode => f.write_str("export records could not be encoded for OTLP"),
            Self::TooLarge => f.write_str("export is too large for one OTLP request"),
            Self::Client => f.write_str("OTLP client could not be created"),
            Self::Send {
                signal,
                failure,
                logs_acknowledged,
            } => {
                let reason = match failure {
                    Failure::NotSent => "connection or TLS failure, request not delivered",
                    Failure::Status => "collector did not acknowledge the request",
                    Failure::Unknown => "outcome unknown, delivery may have happened",
                    Failure::Rejected => "collector rejected records",
                };
                let ack = if *logs_acknowledged {
                    "logs were acknowledged earlier"
                } else {
                    "no signal was acknowledged"
                };
                write!(f, "OTLP export failed for {signal}: {reason}; {ack}")
            }
        }
    }
}

// ── OTLP request DTOs: borrowed, serialised straight from the typed bundle ──

/// Unsigned decimal written through `collect_str`: no per-value allocation.
struct Decimal(u64);

impl Serialize for Decimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum AnyValue<'a> {
    StringValue(&'a str),
    IntValue(Decimal),
}

#[derive(Serialize)]
struct Attr<'a> {
    key: &'a str,
    value: AnyValue<'a>,
}

#[derive(Serialize)]
struct Scope {
    name: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LogsRequest<'a> {
    resource_logs: [ResourceLogs<'a>; 1],
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceLogs<'a> {
    scope_logs: [ScopeLogs<'a>; 1],
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeLogs<'a> {
    scope: Scope,
    log_records: LogRecords<'a>,
}

struct LogRecords<'a>(&'a [PublicUsage]);

impl Serialize for LogRecords<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(LogRecord))
    }
}

struct LogRecord<'a>(&'a PublicUsage);

impl Serialize for LogRecord<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let u = self.0;
        // `timestampMs * 1_000_000` must be positive and fit `u64`.
        let nanos = u64::try_from(u.timestamp_ms)
            .ok()
            .filter(|ms| *ms > 0)
            .and_then(|ms| ms.checked_mul(1_000_000))
            .ok_or_else(|| S::Error::custom("usage time out of range"))?;
        let mut record = serializer.serialize_struct("LogRecord", 3)?;
        record.serialize_field("timeUnixNano", &Decimal(nanos))?;
        record.serialize_field("body", &AnyValue::StringValue("rustain.usage"))?;
        record.serialize_field("attributes", &UsageAttrs(u))?;
        record.end()
    }
}

struct UsageAttrs<'a>(&'a PublicUsage);

impl Serialize for UsageAttrs<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let u = self.0;
        let provenance = match u.provenance {
            PublicProvenance::Observed => "observed",
            PublicProvenance::Unknown => "unknown",
            PublicProvenance::Legacy => "legacy",
        };
        let optional = [
            ("cacheReadTokens", u.cache_read_tokens),
            ("cacheCreationTokens", u.cache_creation_tokens),
            ("reasoningTokens", u.reasoning_tokens),
        ];
        let present = optional.iter().filter(|(_, v)| v.is_some()).count();
        let mut seq = serializer.serialize_seq(Some(3 + present))?;
        seq.serialize_element(&Attr {
            key: "provenance",
            value: AnyValue::StringValue(provenance),
        })?;
        seq.serialize_element(&Attr {
            key: "tokensIn",
            value: AnyValue::IntValue(Decimal(u64::from(u.tokens_in))),
        })?;
        seq.serialize_element(&Attr {
            key: "tokensOut",
            value: AnyValue::IntValue(Decimal(u64::from(u.tokens_out))),
        })?;
        for (key, value) in optional {
            if let Some(v) = value {
                seq.serialize_element(&Attr {
                    key,
                    value: AnyValue::IntValue(Decimal(u64::from(v))),
                })?;
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TracesRequest<'a> {
    resource_spans: [ResourceSpans<'a>; 1],
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceSpans<'a> {
    scope_spans: [ScopeSpans<'a>; 1],
}
#[derive(Serialize)]
struct ScopeSpans<'a> {
    scope: Scope,
    spans: SpanList<'a>,
}

struct SpanList<'a>(&'a [ProviderSpan]);

impl Serialize for SpanList<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(OtlpSpan))
    }
}

struct OtlpSpan<'a>(&'a ProviderSpan);

impl Serialize for OtlpSpan<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let s = self.0;
        s.validate().map_err(S::Error::custom)?;
        let outcome = s.outcome();
        let mut span = serializer.serialize_struct("Span", 8)?;
        span.serialize_field("traceId", s.trace_id())?;
        span.serialize_field("spanId", s.span_id())?;
        span.serialize_field("name", PROVIDER_SPAN_NAME)?;
        span.serialize_field("kind", &3u8)?;
        span.serialize_field("startTimeUnixNano", &Decimal(s.start_unix_nano()))?;
        span.serialize_field("endTimeUnixNano", &Decimal(s.end_unix_nano()))?;
        span.serialize_field(
            "attributes",
            &[Attr {
                key: "outcome",
                value: AnyValue::StringValue(outcome.as_str()),
            }],
        )?;
        span.serialize_field(
            "status",
            &Status {
                code: if outcome == OperationOutcome::Ok {
                    1
                } else {
                    2
                },
            },
        )?;
        span.end()
    }
}

#[derive(Serialize)]
struct Status {
    code: u8,
}

/// `io::Write` that stops accepting bytes at the per-signal cap, so an
/// oversize body is rejected while it is being serialised.
struct Capped {
    buf: Vec<u8>,
    over: bool,
}

impl std::io::Write for Capped {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() + data.len() > MAX_BODY {
            self.over = true;
            return Err(std::io::Error::other("cap"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encode<T: Serialize>(request: &T) -> Result<Vec<u8>, OtlpError> {
    let mut out = Capped {
        buf: Vec::new(),
        over: false,
    };
    match serde_json::to_writer(&mut out, request) {
        Ok(()) => Ok(out.buf),
        Err(_) if out.over => Err(OtlpError::TooLarge),
        Err(_) => Err(OtlpError::Encode),
    }
}

/// Validate and encode both signals (and cap both sizes) before any POST.
/// Empty signals are skipped; logs come first in send order.
fn build(bundle: &ExportBundleV1) -> Result<Vec<(Signal, Vec<u8>)>, OtlpError> {
    let mut requests = Vec::with_capacity(2);
    if !bundle.usage.is_empty() {
        let body = encode(&LogsRequest {
            resource_logs: [ResourceLogs {
                scope_logs: [ScopeLogs {
                    scope: Scope { name: SCOPE },
                    log_records: LogRecords(&bundle.usage),
                }],
            }],
        })?;
        requests.push((Signal::Logs, body));
    }
    if !bundle.spans.is_empty() {
        let body = encode(&TracesRequest {
            resource_spans: [ResourceSpans {
                scope_spans: [ScopeSpans {
                    scope: Scope { name: SCOPE },
                    spans: SpanList(&bundle.spans),
                }],
            }],
        })?;
        requests.push((Signal::Traces, body));
    }
    Ok(requests)
}

// ── Strict ProtoJSON response decoding ──────────────────────────────────────

/// An int64 field kept as raw JSON text so no float rounding can hide an
/// overflow or fraction.
struct Count(String);

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw: &RawValue = <&RawValue>::deserialize(d)?;
        Ok(Self(raw.get().to_owned()))
    }
}

/// Exact integral value of a JSON number or quoted number (fractions and
/// exponents allowed when the result is integral; a quoted form is first
/// decoded as a JSON string, so escapes such as `\u0031` mean what they say).
/// `None` if malformed, nonintegral, or outside `i64`.
fn parse_int64(raw: &str) -> Option<i64> {
    let decoded;
    let t = if raw.starts_with('"') {
        decoded = serde_json::from_str::<String>(raw).ok()?;
        decoded.as_str()
    } else {
        raw
    };
    let b = t.as_bytes();
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut i = 0;
    let neg = b.first() == Some(&b'-');
    if neg {
        i = 1;
    }
    let int_start = i;
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i += digits(i),
        _ => return None,
    }
    let int = &t[int_start..i];
    let mut frac = "";
    if b.get(i) == Some(&b'.') {
        let n = digits(i + 1);
        if n == 0 {
            return None;
        }
        frac = &t[i + 1..i + 1 + n];
        i += 1 + n;
    }
    let mut exp: i64 = 0;
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        let eneg = match b.get(i) {
            Some(b'-') => {
                i += 1;
                true
            }
            Some(b'+') => {
                i += 1;
                false
            }
            _ => false,
        };
        let n = digits(i);
        if n == 0 {
            return None;
        }
        for c in &b[i..i + n] {
            exp = (exp * 10 + i64::from(c - b'0')).min(100_000);
        }
        i += n;
        if eneg {
            exp = -exp;
        }
    }
    if i != b.len() {
        return None;
    }
    let all = format!("{int}{frac}");
    let mantissa = all.trim_start_matches('0');
    if mantissa.is_empty() {
        return Some(0);
    }
    let trimmed = mantissa.trim_end_matches('0');
    let scale = exp - frac.len() as i64 + (mantissa.len() - trimmed.len()) as i64;
    if scale < 0 || trimmed.len() as i64 + scale > 19 {
        return None;
    }
    let value = trimmed
        .parse::<u128>()
        .ok()?
        .checked_mul(10u128.checked_pow(scale as u32)?)?;
    let signed = if neg {
        i128::try_from(value).ok()?.checked_neg()?
    } else {
        i128::try_from(value).ok()?
    };
    i64::try_from(signed).ok()
}

trait PartialView {
    fn rejected(&self) -> Option<&Count>;
    fn message(&self) -> Option<&str>;
}

/// A JSON object only: serde's derived struct visitors also accept arrays
/// (`[null]`), which ProtoJSON never produces for a message.
struct MapOnly<P>(P);

impl<'de, P: Deserialize<'de>> Deserialize<'de> for MapOnly<P> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let raw: &RawValue = <&RawValue>::deserialize(d)?;
        if !raw.get().starts_with('{') {
            return Err(D::Error::custom("expected a JSON object"));
        }
        serde_json::from_str(raw.get())
            .map(Self)
            .map_err(D::Error::custom)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response<P> {
    #[serde(rename = "partialSuccess", alias = "partial_success")]
    partial: Option<MapOnly<P>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogsPartial {
    #[serde(rename = "rejectedLogRecords", alias = "rejected_log_records")]
    rejected: Option<Count>,
    #[serde(rename = "errorMessage", alias = "error_message")]
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TracesPartial {
    #[serde(rename = "rejectedSpans", alias = "rejected_spans")]
    rejected: Option<Count>,
    #[serde(rename = "errorMessage", alias = "error_message")]
    message: Option<String>,
}

impl PartialView for LogsPartial {
    fn rejected(&self) -> Option<&Count> {
        self.rejected.as_ref()
    }
    fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}
impl PartialView for TracesPartial {
    fn rejected(&self) -> Option<&Count> {
        self.rejected.as_ref()
    }
    fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

/// What an accepted (HTTP 200, well-formed) reply means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Success,
    SuccessWithWarning,
}

fn decode_as<P: PartialView + for<'de> Deserialize<'de>>(body: &[u8]) -> Result<Verdict, Failure> {
    if body.trim_ascii_start().first() != Some(&b'{') {
        return Err(Failure::Unknown);
    }
    let response: Response<P> = serde_json::from_slice(body).map_err(|_| Failure::Unknown)?;
    let Some(MapOnly(partial)) = response.partial else {
        return Ok(Verdict::Success);
    };
    let rejected = match partial.rejected() {
        None => 0,
        Some(c) => match parse_int64(&c.0) {
            Some(n) if n >= 0 => n,
            _ => return Err(Failure::Unknown),
        },
    };
    if rejected > 0 {
        return Err(Failure::Rejected);
    }
    Ok(if partial.message().is_some_and(|m| !m.is_empty()) {
        Verdict::SuccessWithWarning
    } else {
        Verdict::Success
    })
}

fn decode(signal: Signal, body: &[u8]) -> Result<Verdict, Failure> {
    match signal {
        Signal::Logs => decode_as::<LogsPartial>(body),
        Signal::Traces => decode_as::<TracesPartial>(body),
    }
}

fn content_type_is_json(headers: &reqwest::header::HeaderMap) -> bool {
    let mut all = headers.get_all(reqwest::header::CONTENT_TYPE).iter();
    match (all.next(), all.next()) {
        (Some(v), None) => v.to_str().is_ok_and(|s| {
            s.split(';')
                .next()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
        }),
        _ => false,
    }
}

fn classify(e: &reqwest::Error) -> Failure {
    if e.is_connect() || e.is_builder() {
        Failure::NotSent
    } else {
        Failure::Unknown
    }
}

fn client() -> Result<reqwest::Client, OtlpError> {
    reqwest::Client::builder()
        .use_rustls_tls()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .http1_only()
        .retry(reqwest::retry::never())
        // A fresh connection per request: no pooled-connection replay.
        .pool_max_idle_per_host(0)
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| OtlpError::Client)
}

async fn post_one(
    client: &reqwest::Client,
    url: String,
    signal: Signal,
    body: Vec<u8>,
) -> Result<Verdict, Failure> {
    let exchange = async {
        let mut response = client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| classify(&e))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(Failure::Status);
        }
        if !content_type_is_json(response.headers()) {
            return Err(Failure::Unknown);
        }
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unknown)? {
            if buf.len() + chunk.len() > MAX_RESPONSE {
                return Err(Failure::Unknown);
            }
            buf.extend_from_slice(&chunk);
        }
        decode(signal, &buf)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, exchange)
        .await
        .unwrap_or(Err(Failure::Unknown))
}

async fn post_all(origin: Origin, requests: Vec<(Signal, Vec<u8>)>) -> Result<(), OtlpError> {
    let client = client()?;
    let mut logs_acknowledged = false;
    let mut warned = false;
    for (signal, body) in requests {
        let verdict = post_one(&client, origin.endpoint(signal), signal, body)
            .await
            .map_err(|failure| OtlpError::Send {
                signal: signal.label(),
                failure,
                logs_acknowledged,
            })?;
        if verdict == Verdict::SuccessWithWarning && !warned {
            warned = true;
            eprintln!("{WARNING}");
        }
        if signal == Signal::Logs {
            logs_acknowledged = true;
        }
    }
    Ok(())
}

/// Send the bundle's usage (logs) and then spans (traces) to `origin`.
/// Async; the caller drives it (the crate-only export entry runs on a
/// blocking worker and uses the current Tokio handle).
pub(super) async fn send_otlp_http(
    origin: &Origin,
    bundle: &ExportBundleV1,
) -> Result<(), OtlpError> {
    let requests = build(bundle)?;
    post_all(origin.clone(), requests).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "0123456789abcdef0123456789abcdef";
    const SPAN_ID: &str = "0123456789abcdef";

    fn span(trace: &str, start: u64, end: u64, outcome: OperationOutcome) -> ProviderSpan {
        ProviderSpan::new(trace.into(), SPAN_ID.into(), start, end, outcome)
    }

    fn usage(ms: i64, provenance: PublicProvenance) -> PublicUsage {
        PublicUsage {
            timestamp_ms: ms,
            provenance,
            tokens_in: 7,
            tokens_out: 2,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: Some(0),
        }
    }

    fn bundle(usage: Vec<PublicUsage>, spans: Vec<ProviderSpan>) -> ExportBundleV1 {
        ExportBundleV1 { v: 1, usage, spans }
    }

    #[test]
    fn origin_accepts_only_bare_https_origins() {
        for ok in [
            "https://localhost",
            "https://localhost/",
            "https://127.0.0.1:4318",
            "https://[::1]:4318/",
            "https://collector.example:443",
        ] {
            assert!(Origin::parse(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://localhost",
            "HTTPS://localhost",
            "https://",
            "https://@localhost",
            "https://u@localhost",
            "https://u:p@localhost",
            "https://localhost/v1/logs",
            "https://localhost//",
            "https://localhost?x=1",
            "https://localhost/?x=1",
            "https://localhost#f",
            "https://localhost:",
            "https://localhost:80a",
            "https://local host",
            "https://localhost\\x",
            "https://[::1",
            "https://a:1:2",
            "ftp://localhost",
            "localhost:4318",
            "",
        ] {
            assert!(Origin::parse(bad).is_none(), "{bad}");
        }
        assert_eq!(
            Origin::parse("https://localhost:443/")
                .unwrap()
                .endpoint(Signal::Logs),
            "https://localhost/v1/logs"
        );
        assert_eq!(
            Origin::parse("https://127.0.0.1:4318")
                .unwrap()
                .endpoint(Signal::Traces),
            "https://127.0.0.1:4318/v1/traces"
        );
    }

    #[test]
    fn int64_forms() {
        for (raw, want) in [
            ("0", 0),
            ("-0", 0),
            ("\"7\"", 7),
            ("7", 7),
            ("1e2", 100),
            ("1.5e1", 15),
            ("\"1E+3\"", 1000),
            ("2.0", 2),
            ("100e-2", 1),
            ("9223372036854775807", i64::MAX),
            ("\"-9223372036854775808\"", i64::MIN),
            ("0e99999", 0),
            ("1e18", 1_000_000_000_000_000_000),
            ("\"\\u0031\"", 1),
            ("\"\\u0031\\u0030e\\u0030\"", 10),
            ("9007199254740993", 9_007_199_254_740_993),
        ] {
            assert_eq!(parse_int64(raw), Some(want), "{raw}");
        }
        for raw in [
            "1.5",
            "1e-1",
            "9223372036854775808",
            "1e19",
            "1e100000",
            "01",
            "+1",
            "1.",
            ".5",
            "1e",
            "\"\"",
            "\" 1\"",
            "\"1",
            "true",
            "\"x\"",
            "\"\\u0031 \"",
            "-9223372036854775809",
        ] {
            assert_eq!(parse_int64(raw), None, "{raw}");
        }
    }

    #[test]
    fn response_success_variants_are_silent() {
        for body in [
            r#"{}"#,
            r#"{"partialSuccess":null}"#,
            r#"{"partialSuccess":{}}"#,
            r#"{"partial_success":{"rejected_log_records":0,"error_message":""}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":"0","errorMessage":null}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":null}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":0e5}}"#,
        ] {
            assert_eq!(
                decode(Signal::Logs, body.as_bytes()),
                Ok(Verdict::Success),
                "{body}"
            );
        }
        assert_eq!(
            decode(
                Signal::Traces,
                br#"{"partialSuccess":{"rejectedSpans":"0"}}"#
            ),
            Ok(Verdict::Success)
        );
    }

    #[test]
    fn escaped_and_large_counts_keep_their_exact_meaning() {
        for (body, want) in [
            (
                r#"{"partialSuccess":{"rejectedLogRecords":"\u0032"}}"#,
                Err(Failure::Rejected),
            ),
            (
                r#"{"partialSuccess":{"rejectedLogRecords":9007199254740993}}"#,
                Err(Failure::Rejected),
            ),
            (
                r#"{"partialSuccess":{"rejectedLogRecords":"\u0030"}}"#,
                Ok(Verdict::Success),
            ),
        ] {
            assert_eq!(decode(Signal::Logs, body.as_bytes()), want, "{body}");
        }
    }

    #[test]
    fn response_warning_and_rejection() {
        assert_eq!(
            decode(Signal::Logs, br#"{"partialSuccess":{"errorMessage":"x"}}"#),
            Ok(Verdict::SuccessWithWarning)
        );
        assert_eq!(
            decode(
                Signal::Traces,
                br#"{"partialSuccess":{"rejected_spans":"2"}}"#
            ),
            Err(Failure::Rejected)
        );
        assert_eq!(
            decode(
                Signal::Logs,
                br#"{"partialSuccess":{"rejectedLogRecords":1e0,"errorMessage":"x"}}"#
            ),
            Err(Failure::Rejected)
        );
    }

    #[test]
    fn response_strictness() {
        for body in [
            "",
            "null",
            "[]",
            "{} {}",
            r#"{"partialSuccess":{}} x"#,
            r#"{"other":1}"#,
            r#"{"partialSuccess":{},"partial_success":{}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":1,"rejected_log_records":1}}"#,
            r#"{"partialSuccess":{"errorMessage":"a","errorMessage":"b"}}"#,
            r#"{"partialSuccess":{"rejectedSpans":0}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":-1}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":0.5}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":"9223372036854775808"}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":true}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":[]}}"#,
            r#"{"partialSuccess":{"errorMessage":5}}"#,
            r#"{"partialSuccess":[]}"#,
            r#"{"partialSuccess":{"extra":1}}"#,
            "[null]",
            r#"{"partialSuccess":[null,null]}"#,
            r#"{"partialSuccess":"x"}"#,
            r#"{"partialSuccess":0}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":"\u0031x"}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":18446744073709551617}}"#,
        ] {
            assert_eq!(
                decode(Signal::Logs, body.as_bytes()),
                Err(Failure::Unknown),
                "{body}"
            );
        }
    }

    #[test]
    fn request_shapes() {
        let b = bundle(
            vec![usage(1_700_000_000_123, PublicProvenance::Observed)],
            vec![span(TRACE, 1000, 2000, OperationOutcome::Ok)],
        );
        let built = build(&b).unwrap();
        assert_eq!(built.len(), 2);
        assert_eq!(built[0].0, Signal::Logs);
        let logs: serde_json::Value = serde_json::from_slice(&built[0].1).unwrap();
        assert_eq!(
            logs,
            serde_json::json!({"resourceLogs":[{"scopeLogs":[{"scope":{"name":"rustain.export"},
              "logRecords":[{"timeUnixNano":"1700000000123000000",
                "body":{"stringValue":"rustain.usage"},
                "attributes":[
                  {"key":"provenance","value":{"stringValue":"observed"}},
                  {"key":"tokensIn","value":{"intValue":"7"}},
                  {"key":"tokensOut","value":{"intValue":"2"}},
                  {"key":"reasoningTokens","value":{"intValue":"0"}}]}]}]}]})
        );
        assert_eq!(built[1].0, Signal::Traces);
        let traces: serde_json::Value = serde_json::from_slice(&built[1].1).unwrap();
        assert_eq!(
            traces,
            serde_json::json!({"resourceSpans":[{"scopeSpans":[{"scope":{"name":"rustain.export"},
              "spans":[{"traceId":TRACE,"spanId":SPAN_ID,
                "name":"rustain.provider.stream_completion","kind":3,
                "startTimeUnixNano":"1000","endTimeUnixNano":"2000",
                "attributes":[{"key":"outcome","value":{"stringValue":"ok"}}],
                "status":{"code":1}}]}]}]})
        );
    }

    #[test]
    fn empty_signals_are_skipped_and_failed_outcome_is_status_two() {
        let usage_only = bundle(vec![usage(5, PublicProvenance::Legacy)], vec![]);
        assert_eq!(build(&usage_only).unwrap().len(), 1);
        let spans_only = bundle(vec![], vec![span(TRACE, 1, 1, OperationOutcome::Deadline)]);
        let built = build(&spans_only).unwrap();
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].0, Signal::Traces);
        assert!(
            String::from_utf8(built[0].1.clone())
                .unwrap()
                .contains(r#""status":{"code":2}"#)
        );
    }

    #[test]
    fn invalid_records_fail_before_any_send() {
        for ms in [0, -5, i64::MAX] {
            let b = bundle(vec![usage(ms, PublicProvenance::Observed)], vec![]);
            assert_eq!(build(&b).unwrap_err(), OtlpError::Encode, "{ms}");
        }
        for bad in [
            span(TRACE, 2000, 999, OperationOutcome::Ok),
            span(TRACE, 0, 5, OperationOutcome::Ok),
            span(
                "00000000000000000000000000000000",
                1,
                2,
                OperationOutcome::Ok,
            ),
            span(
                "0123456789ABCDEF0123456789abcdef",
                1,
                2,
                OperationOutcome::Ok,
            ),
        ] {
            let b = bundle(vec![], vec![bad]);
            assert_eq!(build(&b).unwrap_err(), OtlpError::Encode);
        }
    }

    #[test]
    fn oversize_body_is_rejected_while_serialising() {
        // ~35 bytes of attributes per record; enough rows to pass 4 MiB.
        let rows = vec![usage(5, PublicProvenance::Observed); 40_000];
        let b = bundle(rows, vec![]);
        assert_eq!(build(&b).unwrap_err(), OtlpError::TooLarge);
    }

    #[test]
    fn failure_messages_are_fixed_and_report_earlier_acknowledgement() {
        let e = OtlpError::Send {
            signal: "traces",
            failure: Failure::Unknown,
            logs_acknowledged: true,
        };
        assert_eq!(
            e.to_string(),
            "OTLP export failed for traces: outcome unknown, delivery may have happened; logs were acknowledged earlier"
        );
        let e = OtlpError::Send {
            signal: "logs",
            failure: Failure::NotSent,
            logs_acknowledged: false,
        };
        assert_eq!(
            e.to_string(),
            "OTLP export failed for logs: connection or TLS failure, request not delivered; no signal was acknowledged"
        );
    }

    #[test]
    fn json_content_type_is_exact_and_single() {
        use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
        let mut h = HeaderMap::new();
        assert!(!content_type_is_json(&h));
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert!(content_type_is_json(&h));
        h.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("Application/JSON; charset=utf-8"),
        );
        assert!(content_type_is_json(&h));
        h.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-protobuf"),
        );
        assert!(!content_type_is_json(&h));
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.append(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert!(!content_type_is_json(&h));
    }
}
