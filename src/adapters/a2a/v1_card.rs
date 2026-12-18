//! The signed native A2A 1.0 AgentCard representation (Story 26.6, slice 1).
//!
//! Decision 2 of ADR-26-6-01: a listener that opts in answers an explicit
//! native discovery with a native card whose first interface is JSONRPC/1.0
//! and whose second is JSONRPC/0.3 at the same URL. The card is *projected*
//! from the one [`ServedAgentCard`] the legacy path already builds (so the
//! skill disclosure, ownership marker and truncation rules cannot drift) and
//! only its wire vocabulary changes: `securitySchemes` become the proto-JSON
//! oneof shape (capture 30), `security` becomes `securityRequirements`, and
//! the 0.3-only `supportsAuthenticatedExtendedCard` member is dropped.
//!
//! Signing covers exactly the projected value that is served
//! ([`super::jws::sign_card_value`]); a pinning client verifies the same value
//! with [`super::jws::verify_card_value`]. The listener's card cache serves the
//! native card, and the legacy card with its 0.3 `url`, only when the listener
//! opted in (`server.allowV1`); a listener without it never calls this module.

use serde_json::{Map, Value, json};

use crate::adapters::rap::AgentSigner;

use super::card::{MAX_UNSIGNED_CARD_BYTES, ServedAgentCard};
use super::error::A2aError;
use super::jsonrpc::A2A_PROTOCOL_VERSION;
use super::jws::sign_card_value;
use super::v1_wire::A2A_V1_PROTOCOL_VERSION;

fn refuse(reason: impl Into<String>) -> A2aError {
    A2aError::MalformedCard {
        field: reason.into(),
    }
}

/// Project the legacy served card into the unsigned native 1.0 representation.
pub fn native_card_value(card: &ServedAgentCard) -> Result<Value, A2aError> {
    let mut value = serde_json::to_value(card)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| refuse("card is not an object"))?;

    let url = object
        .get("supportedInterfaces")
        .and_then(|interfaces| interfaces.get(0))
        .and_then(|interface| interface.get("url"))
        .and_then(Value::as_str)
        .ok_or_else(|| refuse("supportedInterfaces[0].url"))?
        .to_owned();
    let interface = |version: &str| json!({ "url": url, "protocolBinding": "JSONRPC", "protocolVersion": version });
    object.insert(
        "supportedInterfaces".to_owned(),
        json!([
            interface(A2A_V1_PROTOCOL_VERSION),
            interface(A2A_PROTOCOL_VERSION)
        ]),
    );
    object.remove("supportsAuthenticatedExtendedCard");

    if let Some(Value::Object(schemes)) = object.remove("securitySchemes") {
        let native = schemes
            .into_iter()
            .map(|(name, scheme)| Ok((name, native_security_scheme(&scheme)?)))
            .collect::<Result<Map<_, _>, A2aError>>()?;
        object.insert("securitySchemes".to_owned(), Value::Object(native));
    }
    if let Some(Value::Array(alternatives)) = object.remove("security") {
        let native = alternatives
            .into_iter()
            .map(native_security_requirement)
            .collect::<Result<Vec<_>, _>>()?;
        object.insert("securityRequirements".to_owned(), Value::Array(native));
    }

    enforce_byte_budget(object);
    Ok(value)
}

/// The legacy `apiKey` declaration as the proto-JSON `apiKeySecurityScheme`
/// member (capture 30). The only scheme the server declares today; anything
/// else is refused rather than guessed at.
fn native_security_scheme(scheme: &Value) -> Result<Value, A2aError> {
    if scheme.get("type").and_then(Value::as_str) != Some("apiKey") {
        return Err(refuse("securitySchemes: only apiKey has a native form"));
    }
    let text = |key: &str| scheme.get(key).and_then(Value::as_str);
    let (Some(name), Some(location)) = (text("name"), text("in")) else {
        return Err(refuse("securitySchemes.apiKey.name"));
    };
    let mut api_key = json!({ "location": location, "name": name });
    if let Some(description) = text("description") {
        api_key["description"] = description.into();
    }
    Ok(json!({ "apiKeySecurityScheme": api_key }))
}

/// `{name: [scope…]}` as `{"schemes": {name: {"list": [scope…]}}}`; an empty
/// scope list is the empty message `{}` exactly as the SDK serialises it.
fn native_security_requirement(alternative: Value) -> Result<Value, A2aError> {
    let Value::Object(schemes) = alternative else {
        return Err(refuse("security"));
    };
    let schemes = schemes
        .into_iter()
        .map(|(name, scopes)| match scopes {
            Value::Array(list) if list.is_empty() => Ok((name, json!({}))),
            Value::Array(list) => Ok((name, json!({ "list": list }))),
            _ => Err(refuse("security scopes")),
        })
        .collect::<Result<Map<_, _>, _>>()?;
    Ok(json!({ "schemes": schemes }))
}

/// Re-apply the card byte budget to the projected value: the second interface
/// and the native security vocabulary cost bytes the legacy measurement did
/// not see. Same rule as the legacy card: shed skills largest-index first,
/// then say so in the truncation marker; never withhold the card.
fn enforce_byte_budget(object: &mut Map<String, Value>) {
    let skill_count = |object: &Map<String, Value>| {
        object
            .get("skills")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    let total = object
        .get("x-rustain-truncated")
        .and_then(|marker| marker.get("totalSkills"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| skill_count(object) as u64);
    let measure = |object: &Map<String, Value>| {
        serde_jcs::to_vec(object).map_or(usize::MAX, |bytes| bytes.len())
    };
    while measure(object) > MAX_UNSIGNED_CARD_BYTES && skill_count(object) > 0 {
        if let Some(Value::Array(skills)) = object.get_mut("skills") {
            skills.pop();
        }
        let disclosed = skill_count(object) as u64;
        object.insert(
            "x-rustain-truncated".to_owned(),
            json!({ "disclosedSkills": disclosed, "totalSkills": total }),
        );
    }
}

/// The legacy representation an opted-in listener serves to a client that did
/// not ask for 1.0 (decision 2): today's card plus the 0.3 top-level `url` and
/// `preferredTransport: JSONRPC`, so an 0.3 SDK, which requires `url`, can
/// discover it. Same budget rule as the native card.
pub fn legacy_dual_card_value(card: &ServedAgentCard) -> Result<Value, A2aError> {
    let mut value = serde_json::to_value(card)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| refuse("card is not an object"))?;
    let url = object
        .get("supportedInterfaces")
        .and_then(|interfaces| interfaces.get(0))
        .and_then(|interface| interface.get("url"))
        .and_then(Value::as_str)
        .ok_or_else(|| refuse("supportedInterfaces[0].url"))?
        .to_owned();
    object.insert("url".to_owned(), Value::String(url));
    object.insert("preferredTransport".to_owned(), "JSONRPC".into());
    enforce_byte_budget(object);
    Ok(value)
}

/// The served bytes of the dual listener's legacy card.
pub fn signed_legacy_dual_card(
    card: &ServedAgentCard,
    signer: &AgentSigner,
) -> Result<String, A2aError> {
    sign_card_value(&legacy_dual_card_value(card)?, signer)
}

/// The served bytes of the native card: projected, then signed over exactly
/// that projection.
pub fn signed_native_card(
    card: &ServedAgentCard,
    signer: &AgentSigner,
) -> Result<String, A2aError> {
    sign_card_value(&native_card_value(card)?, signer)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;
    use crate::adapters::a2a::auth::{A2aServerAuth, ApiKeySet};
    use crate::adapters::a2a::jws::{verify_card, verify_card_value};
    use crate::adapters::a2a::test_fixtures::{v1_capture, v1_capture_file};
    use crate::adapters::rap::IdentityKeyStore;
    use crate::domain::models::capability_id::CapabilityId;
    use crate::domain::models::capability_registry::{CapabilityRegistry, RegisteredCapability};
    use crate::domain::models::{PinnedKey, PinnedKeyAlgorithm, TrustTier};

    fn pin_from(jwk_file: &str) -> PinnedKey {
        let jwk: Value = serde_json::from_str(&v1_capture_file(jwk_file)).unwrap();
        PinnedKey::new(
            PinnedKeyAlgorithm::EdDsa,
            jwk["x"].as_str().unwrap().to_owned(),
            Some(jwk["kid"].as_str().unwrap().to_owned()),
        )
    }

    fn served(capture: &str) -> String {
        v1_capture(capture).response_body
    }

    fn edited(raw: &str, edit: impl FnOnce(&mut Value)) -> String {
        let mut card: Value = serde_json::from_str(raw).unwrap();
        edit(&mut card);
        serde_json::to_string(&card).unwrap()
    }

    /// The same value with every object's members written in reverse order.
    fn reversed(value: &Value) -> String {
        match value {
            Value::Object(map) => {
                let members: Vec<String> = map
                    .iter()
                    .rev()
                    .map(|(key, member)| {
                        format!("{}:{}", Value::from(key.as_str()), reversed(member))
                    })
                    .collect();
                format!("{{ {} }}", members.join(" , "))
            }
            Value::Array(items) => {
                format!(
                    "[ {} ]",
                    items.iter().map(reversed).collect::<Vec<_>>().join(" , ")
                )
            }
            other => other.to_string(),
        }
    }

    #[test]
    fn the_populated_native_card_verifies_with_its_pin_and_yields_the_whole_card() {
        let pin = pin_from("public-jwk-populated.json");
        let card = verify_card_value(&served("20-card-populated"), &pin).expect("capture 20");
        assert_eq!(
            card["capabilities"],
            serde_json::json!({"streaming": false})
        );
        assert_eq!(card["supportedInterfaces"][0]["protocolVersion"], "1.0");
        assert!(card.get("signatures").is_none());
        assert_eq!(card["description"], "Local café task");
    }

    #[test]
    fn member_order_and_whitespace_do_not_change_the_verdict() {
        let pin = pin_from("public-jwk-populated.json");
        let card: Value = serde_json::from_str(&served("20-card-populated")).unwrap();
        assert!(verify_card(&reversed(&card), &pin).is_ok());
        assert!(verify_card(&serde_json::to_string_pretty(&card).unwrap(), &pin).is_ok());
    }

    #[test]
    fn a_card_signed_over_a_cleaned_form_is_refused_with_its_own_pin() {
        // PIN-SUBSET keystone. Capture 01 is signed over the card *without*
        // its `capabilities: {}`; the served bytes keep it. The signature is
        // good, the key is the right one: only strictness refuses it.
        let pin = pin_from("public-jwk.json");
        let raw = served("01-card-v1");
        assert!(matches!(
            verify_card_value(&raw, &pin),
            Err(A2aError::BadSignature)
        ));
        let cleaned = edited(&raw, |card| {
            drop(card.as_object_mut().unwrap().remove("capabilities"))
        });
        assert!(
            verify_card_value(&cleaned, &pin).is_ok(),
            "control: the signature covers the cleaned form, so only strictness refuses the served card"
        );
    }

    #[test]
    fn the_sdk_added_compat_members_outside_the_signature_are_refused() {
        let raw = served("30-card-secured-dual-interface");
        let verdict = verify_card_value(&raw, &pin_from("public-jwk-secured.json"));
        assert!(matches!(verdict, Err(A2aError::BadSignature)));
    }

    #[test]
    fn any_change_to_the_signed_representation_or_its_trust_inputs_refuses() {
        let raw = served("20-card-populated");
        let pin = pin_from("public-jwk-populated.json");
        let signed_header = |header: Value| {
            edited(&raw, |card| {
                card["signatures"][0]["protected"] = URL_SAFE_NO_PAD
                    .encode(serde_json::to_vec(&header).unwrap())
                    .into();
            })
        };
        let refused: Vec<(&str, Result<Value, A2aError>)> = vec![
            (
                "endpoint url",
                verify_card_value(&raw.replace("36467/rpc", "36999/rpc"), &pin),
            ),
            (
                "an added member",
                verify_card_value(&edited(&raw, |card| card["x-extra"] = 1.into()), &pin),
            ),
            (
                "a dropped member",
                verify_card_value(
                    &edited(&raw, |card| {
                        drop(card.as_object_mut().unwrap().remove("version"))
                    }),
                    &pin,
                ),
            ),
            (
                "signatures stripped",
                verify_card_value(
                    &edited(&raw, |card| {
                        drop(card.as_object_mut().unwrap().remove("signatures"))
                    }),
                    &pin,
                ),
            ),
            (
                "signatures emptied",
                verify_card_value(
                    &edited(&raw, |card| card["signatures"] = serde_json::json!([])),
                    &pin,
                ),
            ),
            (
                "another key",
                verify_card_value(&raw, &pin_from("public-jwk.json")),
            ),
            (
                "another algorithm",
                verify_card_value(
                    &signed_header(serde_json::json!({"alg": "ES256", "kid": "loopback"})),
                    &pin,
                ),
            ),
            (
                "another kid in the header",
                verify_card_value(
                    &signed_header(serde_json::json!({"alg": "EdDSA", "kid": "other"})),
                    &pin,
                ),
            ),
        ];
        for (what, verdict) in refused {
            assert!(verdict.is_err(), "{what} must not verify");
        }
        let mut other_kid = pin.clone();
        other_kid.kid = Some("not-loopback".to_owned());
        assert!(matches!(
            verify_card_value(&raw, &other_kid),
            Err(A2aError::KeyIdMismatch { .. })
        ));
    }

    #[test]
    fn captured_security_vocabulary_is_what_the_projection_emits() {
        let secured: Value =
            serde_json::from_str(&served("30-card-secured-dual-interface")).unwrap();
        let legacy_scheme = serde_json::json!({
            "type": "apiKey", "in": "header", "name": "x-api-key", "description": "Shared key",
        });
        assert_eq!(
            native_security_scheme(&legacy_scheme).unwrap()["apiKeySecurityScheme"],
            secured["securitySchemes"]["apiKey"]["apiKeySecurityScheme"]
        );
        assert_eq!(
            native_security_requirement(serde_json::json!({"apiKey": []})).unwrap(),
            secured["securityRequirements"][0]
        );
        assert!(native_security_scheme(&serde_json::json!({"type": "http"})).is_err());
    }

    fn capability(name: &str, description: String) -> RegisteredCapability {
        RegisteredCapability {
            id: CapabilityId {
                protocol: "skill".into(),
                server: String::new(),
                tool: name.into(),
            },
            protocol: "skill".into(),
            provider_id: "test".into(),
            name: name.into(),
            description,
            input_schema: serde_json::json!({}),
            parallel_safe: true,
            trust: TrustTier::Verified,
        }
    }

    async fn signed_native(skills: usize, description_bytes: usize) -> (Value, String, PinnedKey) {
        let registry = Arc::new(CapabilityRegistry::new(None));
        let mut registrations = Vec::new();
        for index in 0..skills {
            registrations.push(
                registry
                    .register(capability(
                        &format!("skill-{index:03}"),
                        "d".repeat(description_bytes),
                    ))
                    .await
                    .expect("register"),
            );
        }
        let key_dir = tempfile::tempdir().unwrap();
        let signer = IdentityKeyStore::new(key_dir.path())
            .load_or_generate()
            .unwrap();
        let auth = A2aServerAuth::ApiKey(ApiKeySet::unbound(vec!["k".into()]));
        let card = ServedAgentCard::from_registry(&registry, "http://127.0.0.1:9/rpc")
            .await
            .with_declared_auth(Some(&auth))
            .with_ownership(signer.identity().peer_id.to_string())
            .with_signature_budget_reserved();
        let served = signed_native_card(&card, &signer).unwrap();
        let pin = PinnedKey::new(
            PinnedKeyAlgorithm::EdDsa,
            URL_SAFE_NO_PAD.encode(&signer.identity().public_key),
            Some(signer.identity().peer_id.to_string()),
        );
        let verified = verify_card_value(&served, &pin).expect("signed over the served projection");
        (verified, served, pin)
    }

    #[tokio::test]
    async fn the_native_projection_is_signed_exactly_as_served() {
        let (card, served, pin) = signed_native(2, 20).await;
        assert_eq!(
            card["supportedInterfaces"],
            serde_json::json!([
                {"url": "http://127.0.0.1:9/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
                {"url": "http://127.0.0.1:9/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "0.3"},
            ])
        );
        assert!(card.get("supportsAuthenticatedExtendedCard").is_none());
        assert!(card.get("security").is_none());
        assert_eq!(
            card["securityRequirements"][0]["schemes"]["apiKey"],
            serde_json::json!({})
        );
        assert!(card["securitySchemes"]["apiKey"]["apiKeySecurityScheme"]["name"].is_string());
        assert_eq!(card["skills"].as_array().unwrap().len(), 2);
        assert!(card["x-rustain-ownership"]["peerId"].is_string());
        // The tampered projection no longer verifies under the same pin.
        let forged = served.replace("127.0.0.1:9", "127.0.0.1:8");
        assert!(matches!(
            verify_card_value(&forged, &pin),
            Err(A2aError::BadSignature)
        ));
    }

    #[tokio::test]
    async fn the_native_card_stays_inside_the_byte_budget_and_says_it_was_cut() {
        let (card, served, _) = signed_native(40, 3000).await;
        assert!(served.len() <= super::super::card::MAX_CARD_BYTES);
        let disclosed = card["skills"].as_array().unwrap().len();
        assert!(disclosed < 40);
        assert_eq!(
            card["x-rustain-truncated"],
            serde_json::json!({"disclosedSkills": disclosed, "totalSkills": 40})
        );
    }

    #[test]
    fn a_card_that_repeats_a_member_name_is_refused_even_with_a_valid_signature() {
        // SEC-05. The signature is over the canonical form of the LAST duplicate;
        // a reader that takes the FIRST would route elsewhere. Neither is accepted.
        let signer = IdentityKeyStore::new(tempfile::tempdir().unwrap().path())
            .load_or_generate()
            .unwrap();
        let pin = PinnedKey::new(
            PinnedKeyAlgorithm::EdDsa,
            URL_SAFE_NO_PAD.encode(&signer.identity().public_key),
            Some(signer.identity().peer_id.to_string()),
        );
        let card = serde_json::json!({
            "name": "n", "supportedInterfaces": [
                {"url": "http://127.0.0.1:1/good", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}]
        });
        let signed = sign_card_value(&card, &signer).unwrap();
        assert!(
            verify_card_value(&signed, &pin).is_ok(),
            "control: the card verifies"
        );
        // Top level: a first `name` the last one overrides.
        let top = signed.replacen("{", "{\"name\":\"EVIL\",", 1);
        // Inside an interface: a first `url` the last one overrides.
        let nested = signed.replacen(
            "\"url\":\"http://127.0.0.1:1/good\"",
            "\"url\":\"http://127.0.0.1:2/evil\",\"url\":\"http://127.0.0.1:1/good\"",
            1,
        );
        assert_ne!(nested, signed);
        for (label, raw) in [("top level", top), ("inside an interface", nested)] {
            // Without the rule the last duplicate wins and the signature holds.
            assert!(serde_json::from_str::<Value>(&raw).is_ok(), "{label}");
            assert!(
                matches!(
                    verify_card_value(&raw, &pin),
                    Err(A2aError::MalformedCard { .. })
                ),
                "{label}: {:?}",
                verify_card_value(&raw, &pin)
            );
        }
        // Reordering and whitespace stay fine.
        let value: Value = serde_json::from_str(&signed).unwrap();
        assert!(verify_card_value(&reversed(&value), &pin).is_ok());
    }
}
