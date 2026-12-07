#[cfg(feature = "openai")]
pub mod http_retry;
pub mod registry;
#[cfg(feature = "openai")]
pub mod request_profile;
pub mod router;
#[cfg(feature = "openai")]
pub mod stream_retry;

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
