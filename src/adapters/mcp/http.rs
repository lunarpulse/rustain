//! Streamable HTTP client transport wiring for MCP (Story 9.9).
//!
//! Three things live here, and they are here rather than in `client.rs`
//! because each is a decision the connect path only *consumes*:
//!
//! 1. [`url_is_loopback`] — **THE** loopback predicate. Ruling A7 tiers
//!    `rustain doctor` on *whose box the server is*, and ruling D2 warns once
//!    on a non-loopback plaintext URL. ⛔ One computation, two consumers: two
//!    independent loopback checks that can disagree is the defect A7 spent its
//!    precision to avoid, so the answer is computed here, once, and travels
//!    with the error (`McpError::Http { local, .. }`) to the doctor.
//! 2. [`transport_config`] — the rmcp transport config, pinned to
//!    [`NeverRetry`] so the SDK's default `ExponentialBackoff` never stacks a
//!    second retry loop underneath rustain's own 5-attempt backoff (AC4).
//! 3. [`classify_init_error`] — the three distinct, actionable HTTP failure
//!    classes AC6 requires, derived from rmcp's real typed errors.
//!
//! ⚠ Naming rmcp's HTTP error types requires naming rmcp's `reqwest`, which is
//! 0.13 — a *different crate* from rustain's own 0.12 at `Cargo.toml:77`. The
//! `reqwest13` alias in `Cargo.toml` binds rmcp's already-present 0.13 under a
//! second name for exactly this reason and adds zero crates to any feature set.

use std::sync::Arc;

use rmcp::service::{ClientInitializeError, RoleClient, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::common::client_side_sse::NeverRetry;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};

use crate::domain::models::{McpServerSource, McpServerSpec};

use super::error::{HttpFailureKind, McpError};

/// The rmcp transport rustain actually builds. Named once so the error
/// downcast in [`classify_init_error`] and the construction site cannot drift
/// apart — `DynamicTransportError::downcast` compares `TypeId::of::<T>()`, so a
/// mismatch here would silently degrade every failure to `ServerError`.
type HttpTransport = StreamableHttpClientTransport<reqwest13::Client>;

/// Process-wide fallback for the static auth token (scope cut ①: an env var,
/// not OAuth). The token is the bare credential — rmcp prepends `Bearer `.
/// Either variable is read only for a server defined in the operator profile;
/// see [`transport_config`].
pub const AUTH_TOKEN_ENV: &str = crate::domain::services::app_credentials::MCP_AUTH_ENV_PREFIX;

/// Per-server override: `RUSTAIN_MCP_HTTP_AUTH_TOKEN_<ID>`, where `<ID>` is the
/// server id upper-cased with every non-alphanumeric byte replaced by `_`.
pub fn auth_token_env_for(server_id: &str) -> String {
    let mut name = String::with_capacity(AUTH_TOKEN_ENV.len() + 1 + server_id.len());
    name.push_str(AUTH_TOKEN_ENV);
    name.push('_');
    for ch in server_id.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch.to_ascii_uppercase());
        } else {
            name.push('_');
        }
    }
    name
}

/// The environment variable that would supply `server_id`'s static bearer:
/// the per-server variable when set, else the shared one when set.
pub(crate) fn token_variable(server_id: &str) -> Option<String> {
    let set = |key: &str| std::env::var(key).is_ok_and(|v| !v.trim().is_empty()); // CONFORMANCE_EXCEPTION: adapters/mcp cannot import the infrastructure wrapper
    let per_server = auth_token_env_for(server_id);
    if set(&per_server) {
        Some(per_server)
    } else if set(AUTH_TOKEN_ENV) {
        Some(AUTH_TOKEN_ENV.to_owned())
    } else {
        None
    }
}

fn auth_token(server_id: &str) -> Option<String> {
    // The shared `env_var_trimmed` wrapper lives in `infrastructure/`, which
    // `adapters/mcp` production code is forbidden to import (17.5a R-4,
    // enforced by `mcp_adapter_production_code_never_imports_infrastructure`).
    // Same shape and same exception as
    // `domain/models/mcp_server_spec.rs::expand_impl`.
    let read = |key: &str| std::env::var(key).ok().map(|v| v.trim().to_owned()); // CONFORMANCE_EXCEPTION: adapters/mcp cannot import the infrastructure wrapper
    read(&auth_token_env_for(server_id))
        .into_iter()
        .chain(read(AUTH_TOKEN_ENV))
        .find(|token| !token.is_empty())
}

/// True when `url`'s host is loopback — `127.0.0.0/8`, `::1`, or the literal
/// hostname `localhost`.
///
/// DNS is deliberately not consulted, matching `a2a/auth.rs`'s bind predicate:
/// a name that resolves to loopback today may not tomorrow, and a warning that
/// flickers with the resolver is worse than no warning. An unparseable URL is
/// **not** loopback — it never reaches the config gate's happy path anyway.
pub fn url_is_loopback(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .is_some_and(|parsed| parsed_url_is_loopback(&parsed))
}

/// Loopback predicate for an already-validated URL.
///
/// Production parses each endpoint once in `McpClientAdapter::new` and carries
/// this verdict through warnings, connect failures, and doctor timeouts.
pub fn parsed_url_is_loopback(parsed: &url::Url) -> bool {
    match parsed.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// True when `url` is a plaintext `http://` URL pointed at a non-loopback host
/// — the exact condition ruling D2 warns about, once, and then allows.
pub fn warrants_plaintext_notice(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "http" && !url_is_loopback(url)
}

/// Build the rmcp transport config for `spec`.
///
/// A static bearer token is attached only when `spec.source` is
/// [`McpServerSource::Profile`]: the token is the operator's credential for
/// the destination the operator wrote, and a workspace file or an ACP client
/// that reuses a server id must not receive it. This is the one attach point.
///
/// ⛔ `retry_config` has **no builder** — the field is assigned directly, which
/// is legal cross-crate because `StreamableHttpClientTransportConfig` is
/// `#[non_exhaustive]` but every field is `pub`.
pub fn transport_config(spec: &McpServerSpec, url: &str) -> StreamableHttpClientTransportConfig {
    let mut config = StreamableHttpClientTransportConfig::with_uri(url.to_owned());
    // AC4: rustain owns the retry loop (5 attempts, 1/2/4/8/16s). The SDK
    // default is `ExponentialBackoff`, which would reconnect the standalone SSE
    // response stream underneath us — a second, invisible retry owner.
    // `NeverRetry` is `#[non_exhaustive]`, so `Default` is the only constructor.
    config.retry_config = Arc::new(NeverRetry::default());
    // Do not replay a POST after session expiry: it may already have executed.
    config.reinit_on_expired_session = false;
    if matches!(spec.source, McpServerSource::Profile { .. })
        && let Some(token) = auth_token(&spec.id)
    {
        config.auth_header = Some(token);
    }
    config
}

/// Construct the transport. Requires a live Tokio runtime: `WorkerTransport::spawn`
/// calls `tokio::spawn` immediately.
///
/// `client` is the anchored OAuth client (23.11, `mcp-oauth`) for an approved
/// numeric-loopback destination; `None` builds the ordinary client.
pub(crate) fn build_transport(
    config: StreamableHttpClientTransportConfig,
    client: Option<reqwest13::Client>,
) -> Result<HttpTransport, McpError> {
    let client = match client {
        Some(client) => client,
        None => {
            crate::adapters::tls_provider::install_ring_crypto_provider();
            reqwest13::Client::builder()
                .pool_max_idle_per_host(0)
                .redirect(reqwest13::redirect::Policy::none())
                .build()
                .map_err(|_| McpError::Internal("failed to construct MCP HTTP client".into()))?
        }
    };
    Ok(StreamableHttpClientTransport::with_client(client, config))
}

/// Map an rmcp initialize failure onto one of AC6's distinct classes.
///
/// `local` is the loopback answer computed ONCE by [`url_is_loopback`] and
/// carried into the error so `rustain doctor` can tier on it (A7).
pub fn classify_init_error(error: ClientInitializeError, local: bool) -> McpError {
    match error {
        ClientInitializeError::Cancelled => McpError::Cancelled,
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            let mut classified = classify_init_error(*fallback, local);
            if let McpError::Http { detail, .. } = &mut classified {
                *detail = format!("discovery failed; legacy initialize: {detail}");
            }
            classified
        }
        ClientInitializeError::TransportError { error, .. } => {
            match error.downcast::<HttpTransport, RoleClient>() {
                Ok(transport_error) => classify_transport_error(transport_error, local),
                Err(_) => McpError::Http {
                    kind: HttpFailureKind::ServerError,
                    local,
                    detail: "HTTP transport failed during startup".into(),
                },
            }
        }
        ClientInitializeError::NoCompatibleProtocolVersion { .. } => McpError::Http {
            kind: HttpFailureKind::ServerError,
            local,
            detail: "no compatible MCP protocol version".into(),
        },
        _ => McpError::Http {
            kind: HttpFailureKind::ServerError,
            local,
            detail: "MCP protocol startup failed".into(),
        },
    }
}

/// Map a post-initialize request failure onto the same HTTP vocabulary used
/// during initialization. `tools/list` is part of `connect()`; allowing it to
/// collapse back to `ToolsListFailed` would hide 401/5xx remediation.
pub fn classify_service_error(error: ServiceError, local: bool) -> McpError {
    match error {
        ServiceError::TransportSend(error) => match error.downcast::<HttpTransport, RoleClient>() {
            Ok(transport_error) => classify_transport_error(transport_error, local),
            Err(_) => McpError::Http {
                kind: HttpFailureKind::ServerError,
                local,
                detail: "HTTP transport failed".into(),
            },
        },
        ServiceError::TransportClosed | ServiceError::Timeout { .. } => McpError::Http {
            kind: HttpFailureKind::Unreachable,
            local,
            detail: error.to_string(),
        },
        ServiceError::Cancelled { .. } => McpError::Cancelled,
        _ => McpError::Http {
            kind: HttpFailureKind::ServerError,
            local,
            detail: "MCP protocol request failed".into(),
        },
    }
}

fn classify_transport_error(error: StreamableHttpError<reqwest13::Error>, local: bool) -> McpError {
    let (kind, detail) = match error {
        StreamableHttpError::AuthRequired(_) => (
            HttpFailureKind::AuthRequired,
            "server demands authentication (WWW-Authenticate challenge)".into(),
        ),
        StreamableHttpError::InsufficientScope(_) => (
            HttpFailureKind::AuthRequired,
            "credential lacks the required scope (WWW-Authenticate challenge)".into(),
        ),
        StreamableHttpError::HttpStatus(status) => (
            HttpFailureKind::ServerError,
            format!("HTTP {}", status.status),
        ),
        StreamableHttpError::SessionExpired => (
            HttpFailureKind::ServerError,
            "HTTP session expired; reconnect before a new call".into(),
        ),
        // The SDK embeds the untrusted response body after the status. Retain
        // only a validated status and never the redirect location or body.
        // A 3xx JSON-RPC error can instead be surfaced by rmcp as a protocol
        // error without its HTTP status; it remains terminal and redacted.
        StreamableHttpError::UnexpectedServerResponse(response)
            if response
                .strip_prefix("HTTP ")
                .and_then(|rest| rest.get(..4))
                .is_some_and(|status| {
                    status.as_bytes()[0] == b'3'
                        && status.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
                        && status.as_bytes()[3] == b' '
                }) =>
        {
            (
                HttpFailureKind::ServerError,
                "HTTP redirect refused; redirects are disabled".into(),
            )
        }
        // The SDK includes unchallenged 401/403 status in this variant along
        // with an untrusted response body. Classify the status, never echo it.
        StreamableHttpError::UnexpectedServerResponse(response)
            if response.starts_with("HTTP 401 ") || response.starts_with("HTTP 403 ") =>
        {
            (
                HttpFailureKind::AuthRequired,
                "server rejected HTTP credentials".into(),
            )
        }
        StreamableHttpError::Client(client_error) => {
            let kind = if looks_like_dns_failure(&client_error) {
                HttpFailureKind::DnsFailure
            } else {
                HttpFailureKind::Unreachable
            };
            (kind, "HTTP connection failed".into())
        }
        _ => (
            HttpFailureKind::ServerError,
            "HTTP transport or protocol failure".into(),
        ),
    };
    McpError::Http {
        kind,
        local,
        detail,
    }
}

/// Resolver failures reach us as an opaque connect error: `reqwest` has no
/// `is_dns()`, and neither `StreamableHttpError` nor `reqwest::Error` exposes
/// the resolver verdict as a variant. The only signal is the message the
/// platform resolver produced, so match on that — and fall back to
/// `Unreachable`, never to a guess that names the operator's config as broken.
fn looks_like_dns_failure(error: &(dyn std::error::Error + 'static)) -> bool {
    const MARKERS: &[&str] = &[
        "dns error",
        "failed to lookup address information",
        "name or service not known",
        "nodename nor servname provided",
        "no such host",
        "temporary failure in name resolution",
    ];
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        let text = err.to_string().to_ascii_lowercase();
        if MARKERS.iter().any(|marker| text.contains(marker)) {
            return true;
        }
        current = err.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sdk_http_transport_builds_after_installing_tls_provider() {
        let config = StreamableHttpClientTransportConfig::with_uri("https://example.com/mcp");
        let _transport = build_transport(config, None).expect("HTTP client should build");
    }

    #[test]
    fn fallback_failure_uses_fallback_class_and_redacts_peer_data() {
        use rmcp::transport::streamable_http_client::AuthRequiredError;

        let fallback = ClientInitializeError::transport::<HttpTransport>(
            StreamableHttpError::AuthRequired(AuthRequiredError::new("secret".into())),
            "initialize",
        );
        let error = classify_init_error(
            ClientInitializeError::LegacyFallbackFailed {
                discover: Box::new(ClientInitializeError::ConnectionClosed("secret".into())),
                fallback: Box::new(fallback),
            },
            true,
        );
        assert!(matches!(
            &error,
            McpError::Http {
                kind: HttpFailureKind::AuthRequired,
                local: true,
                detail,
            } if detail.contains("discovery failed") && detail.contains("WWW-Authenticate")
        ));
        assert!(!error.to_string().contains("secret"));
    }

    #[test]
    fn unchallenged_auth_and_server_status_are_classified_without_response_bodies() {
        use rmcp::transport::streamable_http_client::HttpStatusError;

        let auth = classify_transport_error(
            StreamableHttpError::UnexpectedServerResponse("HTTP 403 Forbidden: secret".into()),
            false,
        );
        assert!(matches!(
            &auth,
            McpError::Http {
                kind: HttpFailureKind::AuthRequired,
                ..
            }
        ));
        assert!(!auth.to_string().contains("secret"));

        let server = classify_transport_error(
            StreamableHttpError::HttpStatus(HttpStatusError::new(503, None)),
            false,
        );
        assert!(matches!(
            &server,
            McpError::Http { kind: HttpFailureKind::ServerError, detail, .. }
                if detail.contains("503")
        ));

        let expired = classify_service_error(
            ServiceError::TransportSend(rmcp::transport::DynamicTransportError::new::<
                HttpTransport,
                RoleClient,
            >(StreamableHttpError::SessionExpired)),
            true,
        );
        assert!(matches!(
            expired,
            McpError::Http { kind: HttpFailureKind::ServerError, detail, .. }
                if detail.contains("session expired") && detail.contains("reconnect")
        ));
    }

    #[test]
    fn redirects_are_terminal_and_redact_peer_data() {
        for status in [301, 302, 303, 307, 308] {
            let error = classify_transport_error(
                StreamableHttpError::UnexpectedServerResponse(
                    format!("HTTP {status} redirect: secret").into(),
                ),
                false,
            );
            assert!(matches!(
                &error,
                McpError::Http { kind: HttpFailureKind::ServerError, detail, .. }
                    if detail.contains("redirect") && !detail.contains("secret")
            ));
        }
    }

    #[test]
    fn loopback_hosts_are_recognised_and_others_are_not() {
        for url in [
            "http://127.0.0.1:13001/mcp",
            "http://127.7.7.7:13001/mcp",
            "http://[::1]:13001/mcp",
            "http://localhost:13001/mcp",
            "http://LOCALHOST:13001/mcp",
            "https://localhost/mcp",
        ] {
            assert!(url_is_loopback(url), "{url} must be loopback");
        }
        for url in [
            "http://0.0.0.0:13001/mcp",
            "http://192.168.1.10:13001/mcp",
            "http://mcp.example.com/mcp",
            "not a url at all",
        ] {
            assert!(!url_is_loopback(url), "{url} must NOT be loopback");
        }
    }

    #[test]
    fn only_plaintext_non_loopback_urls_warrant_the_d2_notice() {
        assert!(warrants_plaintext_notice("http://mcp.example.com/mcp"));
        assert!(warrants_plaintext_notice("http://0.0.0.0:13001/mcp"));
        // Loopback is silent, and https is silent regardless of host.
        assert!(!warrants_plaintext_notice("http://127.0.0.1:13001/mcp"));
        assert!(!warrants_plaintext_notice("http://localhost:13001/mcp"));
        assert!(!warrants_plaintext_notice("https://mcp.example.com/mcp"));
    }

    #[test]
    fn per_server_auth_env_name_is_sanitised() {
        assert_eq!(
            auth_token_env_for("remote-ci"),
            "RUSTAIN_MCP_HTTP_AUTH_TOKEN_REMOTE_CI"
        );
        assert_eq!(
            auth_token_env_for("Acme.Tools"),
            "RUSTAIN_MCP_HTTP_AUTH_TOKEN_ACME_TOOLS"
        );
    }

    #[test]
    fn post_initialize_service_errors_keep_http_vocabulary() {
        let timeout = classify_service_error(
            ServiceError::Timeout {
                timeout: std::time::Duration::from_secs(1),
            },
            true,
        );
        assert!(matches!(
            timeout,
            McpError::Http {
                kind: HttpFailureKind::Unreachable,
                local: true,
                ..
            }
        ));

        let cancelled = classify_service_error(ServiceError::Cancelled { reason: None }, false);
        assert!(matches!(cancelled, McpError::Cancelled));

        let protocol = classify_service_error(ServiceError::UnexpectedResponse, false);
        assert!(matches!(
            protocol,
            McpError::Http {
                kind: HttpFailureKind::ServerError,
                local: false,
                ..
            }
        ));
    }
    /// The end-to-end DNS path cannot be exercised without a resolver query,
    /// and no test in this repo may reach the network — so the *predicate* is
    /// tested against the messages real platform resolvers produce, nested one
    /// level down exactly as `reqwest` nests them.
    #[test]
    fn dns_marker_detection_walks_the_source_chain() {
        #[derive(Debug)]
        struct Wrapper(std::io::Error);
        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("error sending request")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        for message in [
            "dns error: failed to lookup address information: Name or service not known",
            "Temporary failure in name resolution",
            "nodename nor servname provided, or not known",
        ] {
            let error = Wrapper(std::io::Error::other(message));
            assert!(
                looks_like_dns_failure(&error),
                "{message:?} must classify as a DNS failure"
            );
        }

        let refused = Wrapper(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(
            !looks_like_dns_failure(&refused),
            "a refused connection is unreachable, not a DNS failure"
        );
    }
}
