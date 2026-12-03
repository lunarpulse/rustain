//! `rustain export` — one session's recorded usage and spans to exactly one
//! destination (Story 23.8 AC4–AC6).
//!
//! Synchronous entry for the crate's startup dispatch, which calls it from a
//! `spawn_blocking` worker: the OTLP sink is driven with the current Tokio
//! handle (no second thread or runtime), so it must not be called from an
//! async worker thread. Destination and feature validation happen before any
//! source is read and before any network use. Every error prints a fixed
//! string; no path, URL, session ID, parser text or record content.

use std::fmt;
use std::path::Path;

use super::export_file;
use crate::adapters::ledger::export_reader::read_session_export;

/// Counts of exported rows; the only success output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExportCounts {
    pub(crate) usage: usize,
    pub(crate) spans: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExportError {
    /// Not exactly one of `--file` / `--otlp-endpoint`.
    Destination,
    /// `--otlp-endpoint` in a build without `otlp-http`.
    OtlpUnavailable,
    /// Endpoint is not a bare HTTPS origin.
    Endpoint,
    /// Fixed message from the bounded source reader.
    Source(&'static str),
    /// Neither usage nor spans exist for the session.
    NoRecords,
    /// Fixed message from the private-file sink.
    File(&'static str),
    #[cfg(feature = "otlp-http")]
    Otlp(super::export_otlp::OtlpError),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Destination => {
                f.write_str("export needs exactly one of --file or --otlp-endpoint")
            }
            Self::OtlpUnavailable => {
                f.write_str("OTLP/HTTP unavailable in this build; use --file or enable otlp-http")
            }
            Self::Endpoint => {
                f.write_str("--otlp-endpoint must be an https origin (host and optional port only)")
            }
            Self::Source(m) | Self::File(m) => f.write_str(m),
            Self::NoRecords => f.write_str("no records for selected session"),
            #[cfg(feature = "otlp-http")]
            Self::Otlp(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ExportError {}

enum Sink<'a> {
    File(&'a Path),
    #[cfg(feature = "otlp-http")]
    Otlp(super::export_otlp::Origin),
}

/// Export `session_id`'s records to `file` or `otlp_endpoint` (exactly one).
pub(crate) fn run_export(
    session_id: &str,
    file: Option<&Path>,
    otlp_endpoint: Option<&str>,
) -> Result<ExportCounts, ExportError> {
    let sink = match (file, otlp_endpoint) {
        (Some(path), None) => {
            export_file::check_target(path).map_err(ExportError::File)?;
            Sink::File(path)
        }
        (None, Some(endpoint)) => {
            #[cfg(not(feature = "otlp-http"))]
            {
                let _ = endpoint;
                return Err(ExportError::OtlpUnavailable);
            }
            #[cfg(feature = "otlp-http")]
            Sink::Otlp(super::export_otlp::Origin::parse(endpoint).ok_or(ExportError::Endpoint)?)
        }
        _ => return Err(ExportError::Destination),
    };

    let bundle = read_session_export(session_id).map_err(ExportError::Source)?;
    if bundle.usage.is_empty() && bundle.spans.is_empty() {
        return Err(ExportError::NoRecords);
    }
    let counts = ExportCounts {
        usage: bundle.usage.len(),
        spans: bundle.spans.len(),
    };
    match sink {
        Sink::File(path) => {
            export_file::write_private_bundle(path, &bundle).map_err(ExportError::File)?
        }
        #[cfg(feature = "otlp-http")]
        Sink::Otlp(origin) => {
            // `Handle::block_on` is valid on a blocking worker; without a
            // runtime handle there is no transport at all.
            tokio::runtime::Handle::try_current()
                .map_err(|_| ExportError::Otlp(super::export_otlp::OtlpError::Client))?
                .block_on(super::export_otlp::send_otlp_http(&origin, &bundle))
                .map_err(ExportError::Otlp)?
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_must_be_exactly_one() {
        assert_eq!(run_export("s", None, None), Err(ExportError::Destination));
        assert_eq!(
            run_export("s", Some(Path::new("a.json")), Some("https://localhost")),
            Err(ExportError::Destination)
        );
    }

    #[test]
    fn bad_file_targets_fail_before_reading_anything() {
        for bad in ["-", "", "dir/"] {
            assert!(matches!(
                run_export("s", Some(Path::new(bad)), None),
                Err(ExportError::File(_))
            ));
        }
    }

    #[cfg(feature = "otlp-http")]
    #[test]
    fn bad_endpoints_fail_before_reading_anything() {
        for bad in [
            "http://localhost",
            "https://u@localhost",
            "https://localhost/x",
            "x",
        ] {
            assert_eq!(run_export("s", None, Some(bad)), Err(ExportError::Endpoint));
        }
    }

    #[cfg(not(feature = "otlp-http"))]
    #[test]
    fn endpoint_without_feature_is_unavailable_not_a_file() {
        let e = run_export("s", None, Some("https://localhost")).unwrap_err();
        assert_eq!(e, ExportError::OtlpUnavailable);
        assert_eq!(
            e.to_string(),
            "OTLP/HTTP unavailable in this build; use --file or enable otlp-http"
        );
    }

    #[test]
    fn display_strings_are_fixed() {
        assert_eq!(
            ExportError::NoRecords.to_string(),
            "no records for selected session"
        );
        assert_eq!(ExportError::Source("x").to_string(), "x");
    }
}
