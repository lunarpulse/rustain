#[cfg(feature = "openai")]
pub mod effort_negotiation;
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
    let labels: Vec<&str> = ["type", "code"]
        .iter()
        .filter_map(|key| error.get(*key).and_then(serde_json::Value::as_str))
        .collect();
    // A contradictory quota or billing label vetoes the temporary class.
    if labels.iter().any(|label| {
        let label = label.to_ascii_lowercase();
        label.contains("quota") || label.contains("billing") || label.contains("usage_limit")
    }) {
        return false;
    }
    labels
        .iter()
        .any(|label| matches!(*label, "rate_limit_error" | "rate_limit_exceeded"))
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
        // A contradictory quota label vetoes the temporary class.
        assert!(!temporary_throttle_evidence(
            r#"{"error":{"type":"rate_limit_error","code":"insufficient_quota"}}"#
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

#[cfg(test)]
mod endpoint_constructor_tests {
    use crate::domain::models::{ProviderConfig, RedactedUrl};
    use crate::infrastructure::provider_factory::{anthropic_base_url, build_provider_for_config};
    use crate::infrastructure::utils::credential_bearing_url;

    const BAD: [&str; 3] = [
        "https://user:pw@host.example/v1",
        "https://host.example/v1?key=SECRET",
        "https://host.example/v1#SECRET",
    ];

    fn entry(kind: &str, url: &str) -> ProviderConfig {
        ProviderConfig {
            provider_id: kind.into(),
            model_id: "m".into(),
            api_key_env: "RUSTAIN_TEST_UNSET_KEY".into(),
            auth_header: None,
            enabled: true,
            kind: Some(kind.into()),
            base_url: Some(RedactedUrl::new(url.into())),
            context_window: Some(1000),
            supports_tools: None,
            discover_models: false,
            model_filter: vec!["*".into()],
            cache_ttl_seconds: 3600,
            effort_dialect: None,
            credential_authority: Default::default(),
            selection_authority: Default::default(),
        }
    }

    #[test]
    fn every_adapter_refuses_a_credential_bearing_endpoint_before_a_client_exists() {
        for url in BAD {
            for kind in ["anthropic", "openai", "openai-compatible", "ollama"] {
                let error = build_provider_for_config(kind, &entry(kind, url))
                    .err()
                    .unwrap_or_else(|| panic!("{kind} accepted {url}"));
                assert!(!error.to_string().contains("SECRET"), "{error}");
                assert!(!error.to_string().contains("pw@"), "{error}");
            }
        }
    }

    #[cfg(feature = "anthropic")]
    #[test]
    fn the_anthropic_constructor_and_the_env_derived_base_are_checked() {
        use crate::adapters::anthropic::{AnthropicAdapter, AuthMode};
        for url in BAD {
            assert!(
                AnthropicAdapter::new(AuthMode::ApiKey("k".into()), "m".into(), Some(url.into()))
                    .is_err()
            );
            let derived = anthropic_base_url(None, &|name| {
                (name == "ANTHROPIC_BASE_URL").then(|| url.to_owned())
            });
            assert!(credential_bearing_url(&derived), "{url}");
        }
    }

    #[cfg(feature = "ollama")]
    #[test]
    fn an_omitted_base_uses_the_adapters_own_default_and_still_builds() {
        let mut cfg = entry("ollama", "http://localhost:11434");
        cfg.base_url = None;
        assert!(build_provider_for_config("ollama", &cfg).is_ok());
    }

    #[cfg(feature = "ollama")]
    #[test]
    fn the_ollama_constructor_refuses_them_too() {
        for url in BAD {
            assert!(
                crate::adapters::ollama::OllamaAdapter::new("m".into(), Some(url.into())).is_err()
            );
        }
    }
}
