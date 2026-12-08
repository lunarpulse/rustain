//! Numeric-loopback destination validation and the one HTTPS client every
//! OAuth request uses (ADR-23-11-01 A4 / R2-04, R2-05, R2-10).
//!
//! Network authority is checked here, before any credential or approval is
//! consulted: a destination is a candidate only when it is an HTTPS URL whose
//! host is a canonical numeric loopback IP with an explicit port, an exact
//! canonical path and no userinfo, query or fragment. No DNS name (including
//! `localhost`) ever qualifies, so nothing in this module can resolve a name.

use std::net::IpAddr;
use std::time::Duration;

use url::Url;

use super::Refusal;

/// Largest body any peer response may carry before it is refused unread.
pub(crate) const MAX_METADATA_BYTES: usize = 16 * 1024;
/// Largest token / error response body.
pub(crate) const MAX_TOKEN_BYTES: usize = 32 * 1024;
/// Longest accepted bearer or refresh token, in bytes.
pub(crate) const MAX_TOKEN_LEN: usize = 8 * 1024;
/// Deadline for one OAuth request, connect included.
pub(crate) const REQUEST_DEADLINE: Duration = Duration::from_secs(8);

/// An HTTPS URL proven to name a numeric loopback address with an explicit port.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LoopbackHttps {
    url: Url,
}

impl std::fmt::Debug for LoopbackHttps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoopbackHttps(..)")
    }
}

impl LoopbackHttps {
    /// Parse `raw`; it must already be in canonical form (the parsed URL must
    /// serialize back to exactly `raw`), so no ambiguous spelling is accepted.
    pub(crate) fn parse(raw: &str) -> Result<Self, Refusal> {
        let url = Url::parse(raw).map_err(|_| Refusal::Destination)?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
            || url.port().is_none()
        {
            return Err(Refusal::Destination);
        }
        let host_ok = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if !host_ok || url.as_str() != raw {
            return Err(Refusal::Destination);
        }
        let path = url.path();
        let lowered = path.to_ascii_lowercase();
        if path.contains('\\')
            || path.contains("//")
            || lowered.contains("%2e")
            || lowered.contains("%2f")
            || lowered.contains("%5c")
            || path
                .split('/')
                .any(|segment| segment == "." || segment == "..")
        {
            return Err(Refusal::Destination);
        }
        Ok(Self { url })
    }

    pub(crate) fn as_str(&self) -> &str {
        self.url.as_str()
    }

    pub(crate) fn url(&self) -> &Url {
        &self.url
    }

    pub(crate) fn ip(&self) -> Option<IpAddr> {
        match self.url.host() {
            Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
            _ => None,
        }
    }
}

/// The trust anchor an approval pins: PEM certificates and nothing else.
pub(crate) fn parse_anchor(pem: &[u8]) -> Result<Vec<reqwest13::Certificate>, Refusal> {
    let text = std::str::from_utf8(pem).map_err(|_| Refusal::TrustAnchor)?;
    let mut certs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
        let tail = &rest[start..];
        let Some(end) = tail.find("-----END CERTIFICATE-----") else {
            return Err(Refusal::TrustAnchor);
        };
        let block = &tail[..end + "-----END CERTIFICATE-----".len()];
        certs.push(
            reqwest13::Certificate::from_pem(block.as_bytes()).map_err(|_| Refusal::TrustAnchor)?,
        );
        rest = &tail[end + "-----END CERTIFICATE-----".len()..];
        if certs.len() > 4 {
            return Err(Refusal::TrustAnchor);
        }
    }
    if certs.is_empty() {
        return Err(Refusal::TrustAnchor);
    }
    Ok(certs)
}

/// The only HTTPS client OAuth traffic uses: trusts exactly the approved anchor
/// (no platform store), refuses redirects, ignores every proxy variable, keeps
/// no cookies (the `cookies` feature is absent, so none can be kept) and no idle connections, and speaks HTTPS only.
pub(crate) fn anchored_client(
    anchor: &[reqwest13::Certificate],
) -> Result<reqwest13::Client, Refusal> {
    crate::adapters::tls_provider::install_ring_crypto_provider();
    reqwest13::Client::builder()
        .tls_certs_only(anchor.iter().cloned())
        .no_proxy()
        .redirect(reqwest13::redirect::Policy::none())
        .https_only(true)
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_secs(3))
        .timeout(REQUEST_DEADLINE)
        .build()
        .map_err(|_| Refusal::Internal)
}

/// Read a response body, refusing before buffering anything past `max`.
pub(crate) async fn read_bounded(
    mut response: reqwest13::Response,
    max: usize,
) -> Result<Vec<u8>, Refusal> {
    if response
        .content_length()
        .is_some_and(|length| length > max as u64)
    {
        return Err(Refusal::PeerInput);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Refusal::Network)? {
        if body.len() + chunk.len() > max {
            return Err(Refusal::PeerInput);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// True for a token-shaped value: non-empty, bounded, visible ASCII only.
pub(crate) fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_LEN
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_canonical_numeric_loopback_https_with_a_port_qualifies() {
        for good in [
            "https://127.0.0.1:8443/mcp",
            "https://127.0.0.1:1/",
            "https://[::1]:9000/a/b",
        ] {
            assert!(LoopbackHttps::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "https://localhost:8443/mcp",
            "https://example.com:8443/mcp",
            "https://10.0.0.1:8443/mcp",
            "https://0.0.0.0:8443/mcp",
            "http://127.0.0.1:8443/mcp",
            "https://127.0.0.1/mcp",
            "https://127.0.0.1:443/mcp",
            "https://user@127.0.0.1:8443/mcp",
            "https://user:pw@127.0.0.1:8443/mcp",
            "https://127.0.0.1:8443/mcp?x=1",
            "https://127.0.0.1:8443/mcp#frag",
            "https://127.0.0.1:8443/a/../mcp",
            "https://127.0.0.1:8443/a/./mcp",
            "https://127.0.0.1:8443/a//mcp",
            "https://127.0.0.1:8443/a/%2e%2e/mcp",
            "https://127.0.0.1:8443/a%2fmcp",
            "https://127.0.0.1:8443/a\\mcp",
            "https://2130706433:8443/mcp",
            "https://0x7f.0.0.1:8443/mcp",
            "https://127.1:8443/mcp",
            "https://127.0.0.1:8443",
            "HTTPS://127.0.0.1:8443/mcp",
        ] {
            assert!(LoopbackHttps::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn token_shapes_are_bounded_visible_ascii() {
        assert!(valid_token("abc.DEF-123_~+/="));
        assert!(!valid_token(""));
        assert!(!valid_token("a b"));
        assert!(!valid_token("a\nb"));
        assert!(!valid_token(&"x".repeat(MAX_TOKEN_LEN + 1)));
    }
}
