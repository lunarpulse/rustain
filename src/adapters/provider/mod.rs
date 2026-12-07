#[cfg(feature = "openai")]
pub mod http_retry;
pub mod registry;
#[cfg(feature = "openai")]
pub mod request_profile;
pub mod router;
#[cfg(feature = "openai")]
pub mod stream_retry;

tokio::task_local! {
    /// Story 23.6: set for routed or limited provider calls. While true, adapter
    /// internal retries must not resend after delivery may have happened (a
    /// transport failure after the send, a received 5xx/408, an in-stream
    /// failure): the ambiguity surfaces to settlement as unknown usage instead.
    /// Resends before the request could have been accepted (connect failures,
    /// 429 admission rejections) stay allowed.
    pub static NO_AMBIGUOUS_RESEND: bool;
}

/// Whether the current provider call forbids an ambiguous resend.
pub fn ambiguous_resend_forbidden() -> bool {
    NO_AMBIGUOUS_RESEND
        .try_with(|forbidden| *forbidden)
        .unwrap_or(false)
}

/// Story 23.6 AC2: positive evidence that a 429 is temporary throttling — the
/// provider's own typed error says so. A Retry-After header alone is not proof,
/// a quota or billing label is disproof, and an opaque body is neither: it stays
/// terminal.
pub fn temporary_throttle_evidence(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let error = value.get("error").unwrap_or(&value);
    ["type", "code"]
        .iter()
        .filter_map(|key| error.get(*key).and_then(serde_json::Value::as_str))
        .any(|label| matches!(label, "rate_limit_error" | "rate_limit_exceeded"))
}

pub use registry::ProviderRegistry;
pub use router::ProviderRouter;

/// Classify a `reqwest::Error` into the correct domain `ProviderError` variant.
///
/// Transport-level connect/timeout/DNS/request failures → `Offline`;
/// builder/redirect/body/decode errors → `ConnectionFailed`.
/// Called at the adapter boundary — the ONLY place `reqwest::Error` is inspected.
/// All consumers above the adapter match on `ProviderError::{Offline, ConnectionFailed, …}`.
#[cfg(any(feature = "anthropic", feature = "openai", feature = "ollama"))]
pub fn classify_reqwest_error(e: &reqwest::Error) -> crate::domain::errors::ProviderError {
    if e.is_connect() || e.is_timeout() || e.is_request() {
        crate::domain::errors::ProviderError::Offline(e.to_string())
    } else {
        // Builder misconfiguration, redirect loops, body/decode errors, etc.
        crate::domain::errors::ProviderError::ConnectionFailed(e.to_string())
    }
}

/// [`classify_reqwest_error`] for the one send of a billable request. A failure
/// to establish the connection proves no request bytes left this host, so it is
/// the typed [`ConnectFailed`](crate::domain::errors::ProviderError::ConnectFailed)
/// (displayed exactly like `Offline`); every other failure keeps its class,
/// including timeouts that may have followed the send.
#[cfg(any(feature = "anthropic", feature = "openai", feature = "ollama"))]
pub fn classify_send_error(e: &reqwest::Error) -> crate::domain::errors::ProviderError {
    if e.is_connect() {
        crate::domain::errors::ProviderError::ConnectFailed(e.to_string())
    } else {
        classify_reqwest_error(e)
    }
}

#[cfg(test)]
mod failover_evidence_tests {
    use super::temporary_throttle_evidence;

    #[test]
    fn only_a_typed_rate_limit_body_is_temporary() {
        assert!(temporary_throttle_evidence(
            r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#
        ));
        assert!(temporary_throttle_evidence(
            r#"{"error":{"code":"rate_limit_exceeded"}}"#
        ));
        // Quota, opaque and non-JSON 429 bodies are never proof.
        assert!(!temporary_throttle_evidence(
            r#"{"error":{"type":"insufficient_quota"}}"#
        ));
        assert!(!temporary_throttle_evidence(""));
        assert!(!temporary_throttle_evidence("Too Many Requests"));
    }

    #[test]
    fn credential_bearing_endpoints_are_rejected() {
        use crate::infrastructure::utils::credential_bearing_url;
        assert!(credential_bearing_url("https://user:pw@host.example/v1"));
        assert!(credential_bearing_url("https://host.example/v1?key=1"));
        assert!(credential_bearing_url("https://host.example/v1#frag"));
        assert!(credential_bearing_url("not a url"));
        assert!(!credential_bearing_url("https://host.example/v1"));
    }
}
