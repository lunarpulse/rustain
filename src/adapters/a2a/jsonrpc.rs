//! JSON-RPC 2.0 request/response/error layer for the A2A binding.
//!
//! Ruling 12 (Story 17.4b): there is no JSON-RPC infrastructure in this repo —
//! MCP's lives in `rmcp` (closed enums, stdio-only), ACP's in
//! `agent-client-protocol` (stdio, newline-delimited), and RAP is not JSON-RPC.
//! This is the hand-rolled request/response/error layer over `reqwest` POST.
//!
//! Hard rules from the Task 0b spike (each a way to break an agent that would
//! otherwise answer):
//! - **Never send an `A2A-Version` header.** Omission means A2A 0.3 (spec
//!   §3.6.1), matching [`A2A_PROTOCOL_VERSION`]. Never send `1.0`: rustain's
//!   own server refuses it with `-32009`, and the measured v1.0 SDK returns
//!   `-32603`.
//! - **POST only to the resolved `url`, never the origin.** The origin returns a
//!   plain `{"detail":"Not Found"}` 404 a naive client mis-reads as transport
//!   failure.

use serde::{Deserialize, Serialize};

use super::error::A2aError;

/// The A2A interface dialect, resolved per A2A spec §3.6.
pub const A2A_PROTOCOL_VERSION: &str = "0.3";
/// Major.Minor of a version spelling, the one grammar for card selection and
/// listener negotiation: `major.minor` or `major.minor.patch`, ASCII digits only
/// (no sign, no further component, no empty part). The patch is digit-checked,
/// never parsed (spec §3.6), so any patch length is accepted; major and minor
/// must fit a `u32`.
#[must_use]
pub fn a2a_version_pair(value: &str) -> Option<(u32, u32)> {
    fn digits(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
    }

    let mut parts = value.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    if !digits(major) || !digits(minor) {
        return None;
    }
    if parts.next().is_some_and(|patch| !digits(patch)) || parts.next().is_some() {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// The request version header (or query key), per A2A spec §3.6.
pub const A2A_VERSION_HEADER: &str = "A2A-Version";
/// A2A spec §3.6 VersionNotSupportedError; never `-32001`, which is
/// reserved for the task-scoping collapse (ADR-17-4a-01 R21).
pub const CODE_VERSION_NOT_SUPPORTED: i64 = -32009;

/// Standard JSON-RPC parse error.
pub const CODE_PARSE_ERROR: i64 = -32700;
/// Standard JSON-RPC invalid-request error.
pub const CODE_INVALID_REQUEST: i64 = -32600;
/// Standard JSON-RPC invalid-params error.
pub const CODE_INVALID_PARAMS: i64 = -32602;
/// Standard JSON-RPC method-not-found (captured by the spike).
pub const CODE_METHOD_NOT_FOUND: i64 = -32601;
/// Internal error; the v1.0 agent returns this for an unsupported `A2A-Version`.
pub const CODE_INTERNAL_ERROR: i64 = -32603;
/// A2A "Task not found" — `tasks/get`/`tasks/cancel` on an unknown id.
pub const CODE_TASK_NOT_FOUND: i64 = -32001;
/// A2A UnsupportedOperationError: the task cannot accept another message.
pub const CODE_UNSUPPORTED_OPERATION: i64 = -32004;
/// Story 19.16d — this host's admission policy refused an `x-rustain-items/*`
/// write (`server.admission` is `deny`, or `ask`, which has no approval shape
/// for a non-task verb). ⛔ Distinct from [`CODE_TASK_NOT_FOUND`]: a policy
/// refusal is not an addressing failure and leaks no ownership. Chosen clear
/// of the A2A spec's `-32001`–`-32007` because the verb is rustain-namespaced.
pub const CODE_REFUSED_BY_POLICY: i64 = -32040;
/// Story 19.16d — the caller owns the addressed item, and the recipient has
/// already removed it (a tombstone). ⛔ Distinct from [`CODE_TASK_NOT_FOUND`]:
/// ownership is already proven, so folding the two would lie to the owner
/// while protecting nobody, and `AD-1822` requires a tombstone to differ from
/// not-found.
pub const CODE_ITEM_REMOVED: i64 = -32041;

/// A JSON-RPC 2.0 request. `id` is a monotonic correlation key that the response
/// must echo. `params` is pre-built A2A payload JSON.
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: &'static str,
    pub id: u64,
    pub method: String,
    pub params: serde_json::Value,
}

impl JsonRpcRequest {
    /// Build a 2.0 request with the given correlation id.
    pub fn new(id: u64, method: impl Into<String>, params: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            method: method.into(),
            params,
        }
    }
}

/// Inbound JSON-RPC request shape. Kept separate from [`JsonRpcRequest`] so the
/// client can retain a numeric monotonic id while the server echoes any valid
/// JSON-RPC scalar id.
#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcInboundRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: serde_json::Value,
    pub method: String,
    #[serde(default)]
    pub params: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: serde_json::Value,
    pub result: serde_json::Value,
}

impl JsonRpcResponse {
    pub fn new(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcErrorResponse {
    pub jsonrpc: &'static str,
    pub id: serde_json::Value,
    pub error: JsonRpcError,
}

impl JsonRpcErrorResponse {
    pub fn new(id: serde_json::Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            error: JsonRpcError {
                code,
                message: message.into(),
                data: None,
            },
        }
    }
}

/// The `error` object of a JSON-RPC response.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct JsonRpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

/// Raw wire response, deserialized before result/error demux and id correlation.
#[derive(Debug, Deserialize)]
struct JsonRpcResponseRaw {
    #[serde(default)]
    id: serde_json::Value,
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<JsonRpcErrorObject>,
}

/// A classified JSON-RPC error code. Open (`Other`) — the code space is not a
/// closed enum (ADR-17-4a-01 R11 spirit); classification names the codes the
/// spike captured without pretending the set is exhaustive.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonRpcErrorKind {
    MethodNotFound,
    InternalError,
    TaskNotFound,
    /// [`CODE_REFUSED_BY_POLICY`] — the peer's admission policy refused an
    /// `x-rustain-items/*` write (Story 19.16d). Named so the retract's
    /// outcome classifier (Story 19.16f) matches the variant, ⛔ never a
    /// literal code.
    RefusedByPolicy,
    /// [`CODE_ITEM_REMOVED`] — the addressed item is a tombstone (Story
    /// 19.16d). ⛔ Never folded into [`Self::TaskNotFound`]: a tombstone must
    /// be distinguishable from not-found (`AD-1822`).
    ItemRemoved,
    Other(i64),
}

impl JsonRpcErrorKind {
    pub const fn classify(code: i64) -> Self {
        match code {
            CODE_METHOD_NOT_FOUND => Self::MethodNotFound,
            CODE_INTERNAL_ERROR => Self::InternalError,
            CODE_TASK_NOT_FOUND => Self::TaskNotFound,
            CODE_REFUSED_BY_POLICY => Self::RefusedByPolicy,
            CODE_ITEM_REMOVED => Self::ItemRemoved,
            other => Self::Other(other),
        }
    }
}

/// Demux a raw JSON-RPC response body against the request `id`. Returns the
/// `result` value on success; maps an `error` object to a typed
/// [`A2aError::JsonRpc`]; refuses a response whose `id` does not correlate
/// (AC4: correlation-id round-trip), or that carries neither result nor error.
pub fn parse_response(raw: &str, expected_id: u64) -> Result<serde_json::Value, A2aError> {
    let parsed: JsonRpcResponseRaw =
        serde_json::from_str(raw).map_err(|error| A2aError::MalformedResponse {
            reason: format!("not JSON-RPC: {error}"),
        })?;

    // Correlation-id round-trip. JSON-RPC ids may be numbers or strings; accept a
    // numeric id equal to expected, or its string form, and refuse anything else.
    let correlates = match &parsed.id {
        serde_json::Value::Number(number) => number.as_u64() == Some(expected_id),
        serde_json::Value::String(text) => text == &expected_id.to_string(),
        _ => false,
    };
    if !correlates {
        return Err(A2aError::CorrelationMismatch {
            expected: expected_id,
            actual: parsed.id.to_string(),
        });
    }

    match (parsed.result, parsed.error) {
        (_, Some(error)) => Err(A2aError::JsonRpc {
            code: error.code,
            message: error.message,
        }),
        (Some(result), None) => Ok(result),
        (None, None) => Err(A2aError::MalformedResponse {
            reason: "response has neither result nor error".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_serializes_as_json_rpc_2_0_without_version_header_concern() {
        let request = JsonRpcRequest::new(7, "message/send", serde_json::json!({"foo": "bar"}));
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], 7);
        assert_eq!(value["method"], "message/send");
        assert_eq!(value["params"]["foo"], "bar");
    }

    #[test]
    fn result_is_returned_when_id_correlates() {
        let raw = r#"{"jsonrpc":"2.0","id":7,"result":{"status":{"state":"working"}}}"#;
        let result = parse_response(raw, 7).unwrap();
        assert_eq!(result["status"]["state"], "working");
    }

    #[test]
    fn string_id_correlates_with_numeric_request_id() {
        let raw = r#"{"jsonrpc":"2.0","id":"7","result":{"ok":true}}"#;
        assert!(parse_response(raw, 7).is_ok());
    }

    #[test]
    fn mismatched_id_is_refused() {
        let raw = r#"{"jsonrpc":"2.0","id":9,"result":{"ok":true}}"#;
        let error = parse_response(raw, 7).expect_err("id 9 must not correlate with request 7");
        assert!(matches!(
            error,
            A2aError::CorrelationMismatch { expected: 7, .. }
        ));
    }

    #[test]
    fn error_object_maps_to_typed_json_rpc_error() {
        let raw = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32001,"message":"Task not found"}}"#;
        let error = parse_response(raw, 3).expect_err("error object must surface");
        match error {
            A2aError::JsonRpc { code, ref message } => {
                assert_eq!(code, CODE_TASK_NOT_FOUND);
                assert_eq!(message, "Task not found");
                assert_eq!(
                    JsonRpcErrorKind::classify(code),
                    JsonRpcErrorKind::TaskNotFound
                );
            }
            other => panic!("expected JsonRpc error, got {other:?}"),
        }
    }

    #[test]
    fn version_not_supported_classifies_as_internal_error() {
        assert_eq!(
            JsonRpcErrorKind::classify(CODE_INTERNAL_ERROR),
            JsonRpcErrorKind::InternalError
        );
        assert_eq!(
            JsonRpcErrorKind::classify(-32601),
            JsonRpcErrorKind::MethodNotFound
        );
        assert_eq!(
            JsonRpcErrorKind::classify(-40000),
            JsonRpcErrorKind::Other(-40000)
        );
    }

    #[test]
    fn neither_result_nor_error_is_malformed() {
        let raw = r#"{"jsonrpc":"2.0","id":1}"#;
        let error = parse_response(raw, 1).expect_err("empty response is malformed");
        assert!(matches!(error, A2aError::MalformedResponse { .. }));
    }

    #[test]
    fn non_json_body_is_malformed_not_a_panic() {
        // The origin-404 case: `{"detail":"Not Found"}` is valid JSON but has no
        // id → correlation mismatch; a truly non-JSON body is MalformedResponse.
        let error = parse_response("Not Found", 1).expect_err("non-JSON must error");
        assert!(matches!(error, A2aError::MalformedResponse { .. }));
    }
}
