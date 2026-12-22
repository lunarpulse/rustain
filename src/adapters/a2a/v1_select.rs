//! Dialect and endpoint selection for an opted-in peer (Story 26.6, slice 2;
//! ADR-26-6-01 decision 1).
//!
//! One pure function over the **trust-checked** card value: the verified JSON
//! for a pinned peer (`jws::verify_card_value`), the served JSON for a
//! deliberately unpinned one. The endpoint and dialect come from this value
//! only and are chosen once, at discovery; nothing here is consulted again after
//! a failed send, so a native failure can never become a legacy attempt.
//!
//! Selection order:
//!
//! 1. the first `supportedInterfaces[]` entry whose binding is JSON-RPC and whose
//!    `protocolVersion` is explicitly 1.0 (major.minor): the native dialect;
//! 2. else a JSON-RPC interface that explicitly says 0.3, a legacy
//!    `preferredTransport`/`additionalInterfaces` JSON-RPC declaration, or the
//!    legacy top-level `url` with no declared transport: the legacy dialect. A
//!    top-level `protocolVersion`, when present, must itself be 0.3;
//! 3. else a typed refusal.
//!
//! The application `version`, a REST or gRPC URL, and a blank or unknown
//! interface version are never promoted to either dialect, and an unsupported
//! native declaration is not evidence of 0.3.

use serde_json::Value;

use super::client::parse_and_validate_url;
use super::error::A2aError;
use super::jsonrpc::a2a_version_pair;

/// The wire dialect one peer is spoken to in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    /// Slash methods, no `A2A-Version` header: today's wire.
    Legacy,
    /// `SendMessage`/`GetTask`/`CancelTask` with `A2A-Version: 1.0`.
    V1,
}

/// The selected endpoint and dialect, kept together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selected {
    pub url: String,
    pub dialect: Dialect,
}

fn refuse(reason: impl Into<String>) -> A2aError {
    A2aError::NoJsonRpcEndpoint {
        reason: reason.into(),
    }
}

/// Binding spelling comparison key (the same normalization the legacy resolver
/// uses): `JSON-RPC`, `jsonrpc` and `JSONRPC` are one binding.
fn is_jsonrpc(raw: Option<&Value>) -> bool {
    raw.and_then(Value::as_str).is_some_and(|value| {
        value
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_uppercase())
            .eq("JSONRPC".chars())
    })
}

/// `major.minor` of a version spelling: the listener's grammar, shared
/// ([`super::jsonrpc::a2a_version_pair`]). `1.0`, `1.0.2` and `0.3.0` parse; `1`,
/// `v1.0`, `+1.0`, `1.0.1.2`, `` and `1.x` do not.
fn major_minor(raw: &str) -> Option<(u32, u32)> {
    a2a_version_pair(raw.trim())
}

fn is_version(raw: Option<&Value>, wanted: (u32, u32)) -> bool {
    raw.and_then(Value::as_str).and_then(major_minor) == Some(wanted)
}

fn finish(url: Option<&Value>, dialect: Dialect, source: &str) -> Result<Selected, A2aError> {
    let url = url
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            refuse(format!(
                "{source} selects a JSON-RPC binding but carries no url"
            ))
        })?;
    Ok(Selected {
        url: url.to_owned(),
        dialect,
    })
}

const NATIVE: (u32, u32) = (1, 0);
const LEGACY: (u32, u32) = (0, 3);

/// Select the one endpoint and dialect for `card`.
///
/// # Errors
///
/// A typed refusal when the card offers no supported JSON-RPC interface, or the
/// selected URL is missing, malformed or unsafe.
pub(crate) fn select(card: &Value) -> Result<Selected, A2aError> {
    let selected = select_unvalidated(card)?;
    // The https-or-loopback policy applies to the selected URL itself, before
    // anything can be sent to it.
    parse_and_validate_url(&selected.url)?;
    Ok(selected)
}

/// The same selection without the URL policy: the caller must apply
/// [`parse_and_validate_url`] (or refuse the card) before using the URL. Exists
/// so the client can look at the raw selected URL for the publication rules
/// (userinfo, recovery origin) that outrank a stored refusal.
pub(crate) fn select_unvalidated(card: &Value) -> Result<Selected, A2aError> {
    let interfaces: &[Value] = card
        .get("supportedInterfaces")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let jsonrpc_interfaces = || {
        interfaces
            .iter()
            .filter(|entry| is_jsonrpc(entry.get("protocolBinding")))
    };

    // The first explicit 1.0 JSON-RPC interface in card order wins; a missing
    // url there is a refusal, never a fall-through to another dialect.
    if let Some(entry) =
        jsonrpc_interfaces().find(|entry| is_version(entry.get("protocolVersion"), NATIVE))
    {
        return finish(entry.get("url"), Dialect::V1, "supportedInterfaces");
    }
    if let Some(entry) =
        jsonrpc_interfaces().find(|entry| is_version(entry.get("protocolVersion"), LEGACY))
    {
        return finish(entry.get("url"), Dialect::Legacy, "supportedInterfaces");
    }

    // The legacy declarations. A stated top-level protocol version must be 0.3.
    let legacy_version_ok = match card.get("protocolVersion") {
        None | Some(Value::Null) => true,
        Some(version) => is_version(Some(version), LEGACY),
    };
    if legacy_version_ok {
        let transport = card.get("preferredTransport");
        if is_jsonrpc(transport) {
            return finish(card.get("url"), Dialect::Legacy, "preferredTransport");
        }
        if let Some(entry) = card
            .get("additionalInterfaces")
            .and_then(Value::as_array)
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| is_jsonrpc(entry.get("transport")))
            })
        {
            return finish(entry.get("url"), Dialect::Legacy, "additionalInterfaces");
        }
        let transport_absent = transport
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty());
        if card.get("url").is_some_and(|url| !url.is_null()) && transport_absent {
            return finish(card.get("url"), Dialect::Legacy, "url+default-transport");
        }
    }
    Err(refuse(
        "card advertises no supported JSON-RPC interface (no explicit 1.0 or 0.3 JSON-RPC \
         interface and no legacy JSON-RPC declaration)",
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::adapters::a2a::test_fixtures::v1_capture;

    fn served(capture: &str) -> Value {
        serde_json::from_str(&v1_capture(capture).response_body).expect("capture card")
    }

    #[test]
    fn captured_native_cards_select_their_one_native_interface() {
        for capture in [
            "01-card-v1",
            "20-card-populated",
            "30-card-secured-dual-interface",
        ] {
            let selected = select(&served(capture)).expect("native card selects");
            assert_eq!(selected.dialect, Dialect::V1, "{capture}");
            assert!(selected.url.starts_with("http://127.0.0.1:"), "{capture}");
            assert!(selected.url.ends_with("/rpc"), "{capture}");
        }
    }

    #[test]
    fn a_hybrid_prefers_the_first_native_interface_in_card_order() {
        let card = json!({"supportedInterfaces": [
            {"url": "http://127.0.0.1:1/legacy", "protocolBinding": "JSONRPC", "protocolVersion": "0.3"},
            {"url": "http://127.0.0.1:1/first", "protocolBinding": "jsonrpc", "protocolVersion": "1.0.2"},
            {"url": "http://127.0.0.1:1/second", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
        ]});
        let selected = select(&card).expect("selects");
        assert_eq!(
            selected,
            Selected {
                url: "http://127.0.0.1:1/first".to_owned(),
                dialect: Dialect::V1
            }
        );
    }

    #[test]
    fn an_explicit_legacy_interface_or_declaration_selects_the_legacy_dialect() {
        let cards = [
            json!({"supportedInterfaces": [
                {"url": "http://127.0.0.1:1/a", "protocolBinding": "JSONRPC", "protocolVersion": "0.3"}]}),
            json!({"url": "http://127.0.0.1:1/a", "preferredTransport": "JSONRPC", "protocolVersion": "0.3.0"}),
            json!({"url": "http://127.0.0.1:1/x", "preferredTransport": "GRPC",
                   "additionalInterfaces": [{"url": "http://127.0.0.1:1/a", "transport": "JSONRPC"}]}),
            json!({"url": "http://127.0.0.1:1/a"}),
            json!({"url": "http://127.0.0.1:1/a", "preferredTransport": ""}),
        ];
        for card in cards {
            let selected = select(&card).unwrap_or_else(|error| panic!("{card}: {error}"));
            assert_eq!(selected.dialect, Dialect::Legacy, "{card}");
            assert_eq!(selected.url, "http://127.0.0.1:1/a", "{card}");
        }
    }

    #[test]
    fn the_legacy_reference_card_selects_legacy() {
        let selected = select(&served("02-card-v03")).expect("0.3 card");
        assert_eq!(selected.dialect, Dialect::Legacy);
    }

    #[test]
    fn unknown_blank_rest_and_grpc_declarations_are_never_promoted() {
        let refused = [
            // an unknown native version, a blank one, and the application version
            json!({"version": "1.0", "supportedInterfaces": [
                {"url": "http://127.0.0.1:1/a", "protocolBinding": "JSONRPC", "protocolVersion": "2.0"}]}),
            json!({"supportedInterfaces": [
                {"url": "http://127.0.0.1:1/a", "protocolBinding": "JSONRPC", "protocolVersion": ""}]}),
            json!({"supportedInterfaces": [
                {"url": "http://127.0.0.1:1/a", "protocolBinding": "JSONRPC"}]}),
            json!({"version": "1.0", "supportedInterfaces": [
                {"url": "http://127.0.0.1:1/a", "protocolBinding": "JSONRPC", "protocolVersion": "1"}]}),
            // only REST and gRPC
            json!({"supportedInterfaces": [
                {"url": "http://127.0.0.1:1/r", "protocolBinding": "HTTP+JSON", "protocolVersion": "1.0"},
                {"url": "http://127.0.0.1:1/g", "protocolBinding": "GRPC", "protocolVersion": "1.0"}]}),
            json!({"url": "http://127.0.0.1:1/r", "preferredTransport": "HTTP+JSON"}),
            // a legacy shape that states another protocol version
            json!({"url": "http://127.0.0.1:1/a", "preferredTransport": "JSONRPC", "protocolVersion": "1.0.0"}),
            json!({"url": "http://127.0.0.1:1/a", "protocolVersion": "0.2.5"}),
            json!({"name": "no interfaces"}),
        ];
        for card in refused {
            assert!(
                matches!(select(&card), Err(A2aError::NoJsonRpcEndpoint { .. })),
                "{card}"
            );
        }
    }

    #[test]
    fn an_unsupported_native_declaration_is_not_read_as_legacy_but_a_real_legacy_url_still_is() {
        let hybrid = json!({
            "url": "http://127.0.0.1:1/legacy", "preferredTransport": "JSONRPC",
            "supportedInterfaces": [
                {"url": "http://127.0.0.1:1/new", "protocolBinding": "JSONRPC", "protocolVersion": "2.0"}]});
        let selected = select(&hybrid).expect("the legacy declaration is real");
        assert_eq!(selected.url, "http://127.0.0.1:1/legacy");
        assert_eq!(selected.dialect, Dialect::Legacy);
    }

    #[test]
    fn a_selected_native_interface_without_a_usable_url_never_falls_through() {
        let card = json!({
            "url": "http://127.0.0.1:1/legacy", "preferredTransport": "JSONRPC",
            "supportedInterfaces": [
                {"protocolBinding": "JSONRPC", "protocolVersion": "1.0"}]});
        assert!(matches!(
            select(&card),
            Err(A2aError::NoJsonRpcEndpoint { .. })
        ));
    }

    #[test]
    fn a_selected_url_must_be_https_or_loopback_and_parseable() {
        for url in [
            "http://203.0.113.9/rpc",
            "ftp://127.0.0.1/rpc",
            "/relative",
            "not a url",
        ] {
            let card = json!({"supportedInterfaces": [
                {"url": url, "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}]});
            assert!(
                matches!(select(&card), Err(A2aError::UnsafeUrl { .. })),
                "{url}"
            );
        }
        let card = json!({"supportedInterfaces": [
            {"url": "https://agent.example/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}]});
        assert_eq!(select(&card).expect("https").dialect, Dialect::V1);
    }

    #[test]
    fn selection_and_listener_share_one_version_grammar() {
        for malformed in [
            "1.0.1.2", "+1.0", "1.0.", "1.0.x", "1", "v1.0", "1.+0", "-1.0", " ",
        ] {
            let card = json!({"supportedInterfaces": [
                {"url": "http://127.0.0.1:1/rpc", "protocolBinding": "JSONRPC",
                 "protocolVersion": malformed}]});
            assert!(
                select(&card).is_err(),
                "{malformed:?} is no interface version"
            );
            assert_eq!(a2a_version_pair(malformed.trim()), None, "{malformed:?}");
        }
        // A valid patch of any length is a patch, for both.
        let card = json!({"supportedInterfaces": [
            {"url": "http://127.0.0.1:1/rpc", "protocolBinding": "JSONRPC",
             "protocolVersion": "1.0.99999999999999999999"}]});
        assert_eq!(select(&card).expect("selects").dialect, Dialect::V1);
        assert_eq!(a2a_version_pair("1.0.99999999999999999999"), Some((1, 0)));
    }
}
