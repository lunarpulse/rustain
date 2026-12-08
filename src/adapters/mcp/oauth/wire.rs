//! Credential-free metadata fetches and token-endpoint exchanges, every body
//! capped before buffering and every security field strictly typed
//! (ADR-23-11-01 R2-04, R2-05, R2-10). Peer text never reaches a status: callers
//! see a [`Refusal`], never a URL, challenge, body, code, verifier or token.

use serde::Deserialize;

use super::Refusal;
use super::net::{self, LoopbackHttps, MAX_METADATA_BYTES, MAX_TOKEN_BYTES};

/// GET an approved metadata URL without any credential, cookie or redirect.
pub(crate) async fn fetch_json(
    client: &reqwest13::Client,
    url: &LoopbackHttps,
) -> Result<Vec<u8>, Refusal> {
    let response = client
        .get(url.as_str())
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| Refusal::Network)?;
    if response.status() != reqwest13::StatusCode::OK {
        return Err(Refusal::PeerInput);
    }
    let json = response
        .headers()
        .get(reqwest13::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"));
    if !json {
        return Err(Refusal::PeerInput);
    }
    net::read_bounded(response, MAX_METADATA_BYTES).await
}

/// Protected-resource metadata (RFC 9728), the fields that matter.
#[derive(Deserialize)]
pub(crate) struct ResourceMetadata {
    pub(crate) resource: String,
    pub(crate) authorization_servers: Vec<String>,
    #[serde(default)]
    pub(crate) scopes_supported: Option<Vec<String>>,
}

/// Authorization-server metadata (RFC 8414), the fields that matter.
#[derive(Deserialize)]
pub(crate) struct IssuerMetadata {
    pub(crate) issuer: String,
    pub(crate) authorization_endpoint: String,
    pub(crate) token_endpoint: String,
    #[serde(default)]
    pub(crate) code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub(crate) token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    pub(crate) authorization_response_iss_parameter_supported: Option<bool>,
}

#[derive(Deserialize)]
struct TokenBody {
    access_token: String,
    token_type: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

/// A structurally valid token response.
pub(crate) struct TokenSuccess {
    pub(crate) access_token: String,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_in: u64,
    pub(crate) scope: Option<String>,
}

impl Drop for TokenSuccess {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.access_token.zeroize();
        if let Some(token) = &mut self.refresh_token {
            token.zeroize();
        }
    }
}

impl std::fmt::Debug for TokenSuccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenSuccess(..)")
    }
}

/// What a token request is known to have done.
#[derive(Debug)]
pub(crate) enum TokenOutcome {
    Success(TokenSuccess),
    /// The issuer definitively refused the grant (`invalid_grant`).
    Definitive,
    /// The request is known not to have been processed (never connected, or a
    /// structured rejection / temporary-unavailable error).
    NotProcessed,
    /// Sent, outcome unknown: lost reply, timeout, malformed or unexpected answer.
    Uncertain,
}

/// POST a form to the approved token endpoint and classify the outcome.
pub(crate) async fn token_request(
    client: &reqwest13::Client,
    endpoint: &LoopbackHttps,
    form: &[(&str, &str)],
) -> TokenOutcome {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form.iter().copied())
        .finish();
    let response = client
        .post(endpoint.as_str())
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(body)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) if error.is_connect() => return TokenOutcome::NotProcessed,
        Err(_) => return TokenOutcome::Uncertain,
    };
    let status = response.status();
    let Ok(bytes) = net::read_bounded(response, MAX_TOKEN_BYTES).await else {
        return TokenOutcome::Uncertain;
    };
    if status == reqwest13::StatusCode::OK {
        return match serde_json::from_slice::<TokenBody>(&bytes) {
            Ok(body) if body.token_type.eq_ignore_ascii_case("bearer") => {
                if !net::valid_token(&body.access_token)
                    || body
                        .refresh_token
                        .as_deref()
                        .is_some_and(|t| !net::valid_token(t) || t == body.access_token)
                {
                    return TokenOutcome::Uncertain;
                }
                TokenOutcome::Success(TokenSuccess {
                    access_token: body.access_token.clone(),
                    refresh_token: body.refresh_token.clone(),
                    expires_in: body.expires_in.unwrap_or(300).clamp(1, 86_400),
                    scope: body.scope.clone(),
                })
            }
            _ => TokenOutcome::Uncertain,
        };
    }
    let Ok(error) = serde_json::from_slice::<ErrorBody>(&bytes) else {
        return TokenOutcome::Uncertain;
    };
    if status.is_client_error() {
        if error.error == "invalid_grant" {
            TokenOutcome::Definitive
        } else {
            TokenOutcome::NotProcessed
        }
    } else if status.is_server_error()
        && matches!(
            error.error.as_str(),
            "temporarily_unavailable" | "server_error"
        )
    {
        TokenOutcome::NotProcessed
    } else {
        TokenOutcome::Uncertain
    }
}

/// The granted scope must not exceed the approved scopes.
pub(crate) fn scope_within(granted: Option<&str>, approved: &[String]) -> Option<String> {
    match granted {
        None => Some(approved.join(" ")),
        // An empty or space-only scope is not a grant of anything narrower: it is
        // refused so no consumer can read it as "unrestricted".
        Some(scope) => (scope.split(' ').any(|s| !s.is_empty())
            && scope
                .split(' ')
                .filter(|s| !s.is_empty())
                .all(|s| approved.iter().any(|a| a == s)))
        .then(|| scope.to_owned()),
    }
}
