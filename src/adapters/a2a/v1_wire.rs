//! The native A2A 1.0 JSON-RPC wire codec (Story 26.6, slice 1; ADR-26-6-01
//! decision 3).
//!
//! Boundary translation only. The decoders turn a native result into the
//! 0.3-shaped value the one lifecycle and permission implementation already
//! consumes ([`super::lifecycle::TaskSnapshot::from_result`]); the encoders do
//! the reverse for the native server projection. There is no second state
//! machine: the eight captured `TASK_STATE_*` spellings map onto the existing
//! [`A2aTaskState`].
//!
//! Every shape here is taken from the Task 0b capture ledger
//! (`tests/fixtures/a2a-v1-capture-2026-12-17`): `SendMessage`, `GetTask` and
//! `CancelTask`; `ROLE_USER`/`ROLE_AGENT`; parts without `kind`; exactly one of
//! `result.task` and `result.message` for a send; a bare task for get/cancel.
//! A reply of the other dialect (a `kind` discriminator, a lowercase state, a
//! bare task under a send) is a typed refusal, never a success.
//!
//! Nothing in this module is reachable from the default build: the client and
//! server slices are its first production callers.

use serde_json::{Map, Value, json};

use crate::domain::models::RapTaskState;

use super::error::A2aError;
use super::jsonrpc::{
    CODE_METHOD_NOT_FOUND, CODE_TASK_NOT_FOUND, CODE_VERSION_NOT_SUPPORTED, JsonRpcError,
};
use super::task::A2aTaskState;

/// The protocol version a native request carries in `A2A-Version`.
pub const A2A_V1_PROTOCOL_VERSION: &str = "1.0";
pub const SEND_MESSAGE_METHOD: &str = "SendMessage";
pub const GET_TASK_METHOD: &str = "GetTask";
pub const CANCEL_TASK_METHOD: &str = "CancelTask";

const ERROR_INFO_TYPE: &str = "type.googleapis.com/google.rpc.ErrorInfo";
const ERROR_DOMAIN: &str = "a2a-protocol.org";

fn malformed(reason: impl Into<String>) -> A2aError {
    A2aError::MalformedResponse {
        reason: reason.into(),
    }
}

// ── task states ─────────────────────────────────────────────────────────────

/// The eight captured native spellings (captures 03–06, 14–16, 26–28). The
/// proto zero value `TASK_STATE_UNSPECIFIED` was never observed and is not a
/// state a peer can legitimately report, so it is refused like any other
/// unrecognised spelling.
const STATES: [(&str, A2aTaskState); 8] = [
    ("TASK_STATE_SUBMITTED", A2aTaskState::Submitted),
    ("TASK_STATE_WORKING", A2aTaskState::Working),
    ("TASK_STATE_INPUT_REQUIRED", A2aTaskState::InputRequired),
    ("TASK_STATE_AUTH_REQUIRED", A2aTaskState::AuthRequired),
    ("TASK_STATE_COMPLETED", A2aTaskState::Completed),
    ("TASK_STATE_FAILED", A2aTaskState::Failed),
    ("TASK_STATE_CANCELED", A2aTaskState::Canceled),
    ("TASK_STATE_REJECTED", A2aTaskState::Rejected),
];

pub fn state_from_wire(raw: &str) -> Result<A2aTaskState, A2aError> {
    STATES
        .iter()
        .find(|(wire, _)| *wire == raw)
        .map(|(_, state)| *state)
        .ok_or_else(|| A2aError::UnknownTaskState {
            raw: raw.to_owned(),
        })
}

/// `A2aTaskState::Unknown` is the 0.3 spec's hold-and-poll value; 1.0 has no
/// spelling for it, so it cannot be put on the native wire.
pub fn state_to_wire(state: A2aTaskState) -> Result<&'static str, A2aError> {
    STATES
        .iter()
        .find(|(_, candidate)| *candidate == state)
        .map(|(wire, _)| *wire)
        .ok_or_else(|| malformed("task state has no native 1.0 spelling"))
}

/// Domain → native wire. Exhaustive: a new domain state fails to compile here
/// until it has a native spelling.
pub const fn rap_to_wire(state: RapTaskState) -> &'static str {
    match state {
        RapTaskState::Submitted => "TASK_STATE_SUBMITTED",
        RapTaskState::Working => "TASK_STATE_WORKING",
        RapTaskState::InputRequired => "TASK_STATE_INPUT_REQUIRED",
        RapTaskState::AuthRequired => "TASK_STATE_AUTH_REQUIRED",
        RapTaskState::Completed => "TASK_STATE_COMPLETED",
        RapTaskState::Failed => "TASK_STATE_FAILED",
        RapTaskState::Canceled => "TASK_STATE_CANCELED",
        RapTaskState::Rejected => "TASK_STATE_REJECTED",
    }
}

// ── value helpers ───────────────────────────────────────────────────────────

fn object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, A2aError> {
    value
        .as_object()
        .ok_or_else(|| malformed(format!("{what} is not an object")))
}

/// A required string member; empty allowed (a text part may be empty).
fn string<'a>(source: &'a Map<String, Value>, key: &str, what: &str) -> Result<&'a str, A2aError> {
    source
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| malformed(format!("{what} has no string {key}")))
}

/// A required identity: a non-empty string.
fn identity<'a>(
    source: &'a Map<String, Value>,
    key: &str,
    what: &str,
) -> Result<&'a str, A2aError> {
    match string(source, key, what)? {
        "" => Err(malformed(format!("{what} has an empty {key}"))),
        value => Ok(value),
    }
}

/// Copy `key` when present, requiring the member to be a string (or an object
/// for `metadata`); an absent member stays absent, a mistyped one refuses.
fn carry(
    source: &Map<String, Value>,
    target: &mut Map<String, Value>,
    (from, to): (&str, &str),
    what: &str,
) -> Result<(), A2aError> {
    let Some(value) = source.get(from) else {
        return Ok(());
    };
    let well_typed = if from == "metadata" {
        value.is_object()
    } else {
        value.is_string()
    };
    if !well_typed {
        return Err(malformed(format!("{what} {from} has the wrong type")));
    }
    target.insert(to.to_owned(), value.clone());
    Ok(())
}

fn items<'a>(
    source: &'a Map<String, Value>,
    key: &str,
    what: &str,
) -> Result<&'a [Value], A2aError> {
    source
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| malformed(format!("{what} has no {key} array")))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    ToLegacy,
    ToNative,
}

/// A native member carrying the legacy `kind` discriminator is the other
/// dialect's shape, not a tolerable extra.
fn no_kind(source: &Map<String, Value>, what: &str) -> Result<(), A2aError> {
    if source.contains_key("kind") {
        return Err(malformed(format!(
            "{what} carries the 0.3 kind discriminator"
        )));
    }
    Ok(())
}

// ── parts, messages, tasks ──────────────────────────────────────────────────

fn part(value: &Value, direction: Direction) -> Result<Value, A2aError> {
    let source = object(value, "part")?;
    let mut out = Map::new();
    carry(source, &mut out, ("metadata", "metadata"), "part")?;
    match direction {
        Direction::ToLegacy => {
            no_kind(source, "part")?;
            let present: Vec<&str> = ["text", "data", "raw", "url"]
                .into_iter()
                .filter(|member| source.contains_key(*member))
                .collect();
            let [member] = present.as_slice() else {
                return Err(malformed(
                    "part must carry exactly one of text, data, raw, url",
                ));
            };
            match *member {
                "text" => {
                    out.insert("kind".to_owned(), "text".into());
                    out.insert("text".to_owned(), string(source, "text", "part")?.into());
                }
                "data" => {
                    out.insert("kind".to_owned(), "data".into());
                    out.insert("data".to_owned(), source["data"].clone());
                }
                _ => {
                    let mut file = Map::new();
                    let key = if *member == "raw" { "bytes" } else { "uri" };
                    file.insert(key.to_owned(), string(source, member, "part")?.into());
                    carry(source, &mut file, ("filename", "name"), "part")?;
                    carry(source, &mut file, ("mediaType", "mimeType"), "part")?;
                    out.insert("kind".to_owned(), "file".into());
                    out.insert("file".to_owned(), Value::Object(file));
                }
            }
        }
        Direction::ToNative => match string(source, "kind", "part")? {
            "text" => {
                out.insert("text".to_owned(), string(source, "text", "part")?.into());
            }
            "data" => {
                out.insert(
                    "data".to_owned(),
                    source.get("data").cloned().unwrap_or(Value::Null),
                );
            }
            "file" => {
                let file = object(source.get("file").unwrap_or(&Value::Null), "file part")?;
                let content = if file.contains_key("bytes") {
                    ("bytes", "raw")
                } else {
                    ("uri", "url")
                };
                carry(file, &mut out, content, "file part")?;
                carry(file, &mut out, ("name", "filename"), "file part")?;
                carry(file, &mut out, ("mimeType", "mediaType"), "file part")?;
                if !out.contains_key("raw") && !out.contains_key("url") {
                    return Err(malformed("file part has neither bytes nor uri"));
                }
            }
            other => return Err(malformed(format!("part kind {other:?} has no native form"))),
        },
    }
    Ok(Value::Object(out))
}

fn parts(source: &Map<String, Value>, direction: Direction, what: &str) -> Result<Value, A2aError> {
    items(source, "parts", what)?
        .iter()
        .map(|value| part(value, direction))
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

fn message(value: &Value, direction: Direction) -> Result<Value, A2aError> {
    let source = object(value, "message")?;
    let mut out = Map::new();
    let role = match (direction, string(source, "role", "message")?) {
        (Direction::ToLegacy, "ROLE_USER") => "user",
        (Direction::ToLegacy, "ROLE_AGENT") => "agent",
        (Direction::ToNative, "user") => "ROLE_USER",
        (Direction::ToNative, "agent") => "ROLE_AGENT",
        _ => return Err(malformed("message role is not valid in this dialect")),
    };
    match direction {
        Direction::ToLegacy => {
            no_kind(source, "message")?;
            out.insert("kind".to_owned(), "message".into());
        }
        Direction::ToNative => {}
    }
    out.insert(
        "messageId".to_owned(),
        identity(source, "messageId", "message")?.into(),
    );
    out.insert("role".to_owned(), role.into());
    out.insert("parts".to_owned(), parts(source, direction, "message")?);
    for key in ["taskId", "contextId", "metadata"] {
        carry(source, &mut out, (key, key), "message")?;
    }
    Ok(Value::Object(out))
}

fn artifact(value: &Value, direction: Direction) -> Result<Value, A2aError> {
    let source = object(value, "artifact")?;
    let mut out = Map::new();
    out.insert(
        "artifactId".to_owned(),
        identity(source, "artifactId", "artifact")?.into(),
    );
    out.insert("parts".to_owned(), parts(source, direction, "artifact")?);
    for key in ["name", "description", "metadata"] {
        carry(source, &mut out, (key, key), "artifact")?;
    }
    Ok(Value::Object(out))
}

type Translate = fn(&Value, Direction) -> Result<Value, A2aError>;

fn task(value: &Value, direction: Direction) -> Result<Value, A2aError> {
    let source = object(value, "task")?;
    let mut out = Map::new();
    if direction == Direction::ToLegacy {
        no_kind(source, "task")?;
        out.insert("kind".to_owned(), "task".into());
    }
    out.insert("id".to_owned(), identity(source, "id", "task")?.into());
    carry(source, &mut out, ("contextId", "contextId"), "task")?;

    let status = object(source.get("status").unwrap_or(&Value::Null), "task status")?;
    let raw_state = string(status, "state", "task status")?;
    let state = match direction {
        Direction::ToLegacy => state_from_wire(raw_state)?.as_wire(),
        Direction::ToNative => state_to_wire(A2aTaskState::from_wire(raw_state)?)?,
    };
    let mut status_out = Map::new();
    status_out.insert("state".to_owned(), state.into());
    carry(
        status,
        &mut status_out,
        ("timestamp", "timestamp"),
        "task status",
    )?;
    if let Some(status_message) = status.get("message") {
        status_out.insert("message".to_owned(), message(status_message, direction)?);
    }
    out.insert("status".to_owned(), Value::Object(status_out));

    let translators: [(&str, Translate); 2] = [("history", message), ("artifacts", artifact)];
    for (key, translate) in translators {
        if source.contains_key(key) {
            let translated = items(source, key, "task")?
                .iter()
                .map(|entry| translate(entry, direction))
                .collect::<Result<Vec<_>, _>>()?;
            out.insert(key.to_owned(), Value::Array(translated));
        }
    }
    carry(source, &mut out, ("metadata", "metadata"), "task")?;
    Ok(Value::Object(out))
}

/// A native task as the 0.3-shaped value the lifecycle consumes.
pub fn task_from_native(value: &Value) -> Result<Value, A2aError> {
    task(value, Direction::ToLegacy)
}

/// A 0.3-shaped task as its native projection (the native server's reply).
pub fn task_to_native(value: &Value) -> Result<Value, A2aError> {
    task(value, Direction::ToNative)
}

pub fn message_from_native(value: &Value) -> Result<Value, A2aError> {
    message(value, Direction::ToLegacy)
}

pub fn message_to_native(value: &Value) -> Result<Value, A2aError> {
    message(value, Direction::ToNative)
}

// ── results ─────────────────────────────────────────────────────────────────

/// The decoded answer to `SendMessage`. A message is an immediate answer with
/// no task to poll; it never becomes a task.
#[derive(Debug, Clone, PartialEq)]
pub enum SendOutcome {
    Task(Value),
    Message(Value),
}

/// Decode a `SendMessage` result: an object holding exactly one member, `task`
/// or `message`. Both, neither, extra members, or a bare 0.3 task are refused.
pub fn decode_send_result(result: &Value) -> Result<SendOutcome, A2aError> {
    let source = object(result, "send result")?;
    match (source.get("task"), source.get("message"), source.len()) {
        (Some(value), None, 1) => task_from_native(value).map(SendOutcome::Task),
        (None, Some(value), 1) => message_from_native(value).map(SendOutcome::Message),
        (Some(_), Some(_), _) => Err(malformed("send result carries both task and message")),
        _ => Err(malformed(
            "send result is not exactly one of task or message",
        )),
    }
}

/// Decode a `GetTask` or `CancelTask` result: the bare task.
pub fn decode_task_result(result: &Value) -> Result<Value, A2aError> {
    task_from_native(result)
}

/// Encode a 0.3-shaped task or message as a `SendMessage` result.
pub fn encode_send_result(outcome: &SendOutcome) -> Result<Value, A2aError> {
    Ok(match outcome {
        SendOutcome::Task(value) => json!({ "task": task_to_native(value)? }),
        SendOutcome::Message(value) => json!({ "message": message_to_native(value)? }),
    })
}

// ── requests ────────────────────────────────────────────────────────────────

/// Native `SendMessage` params from the 0.3-shaped `{ "message": … }` the one
/// message builder produces. Native client sends request an immediate return
/// (ADR decision 4) so the first answer is the snapshot, not a held request.
pub fn send_message_params(
    legacy_params: &Value,
    return_immediately: bool,
) -> Result<Value, A2aError> {
    let source = object(legacy_params, "send params")?;
    let legacy_message = source
        .get("message")
        .ok_or_else(|| malformed("send params have no message"))?;
    let mut params = json!({ "message": message_to_native(legacy_message)? });
    if return_immediately {
        params["configuration"] = json!({ "returnImmediately": true });
    }
    Ok(params)
}

/// `GetTask` / `CancelTask` params: the id, plus `metadata` carrying the
/// rustain item capability when the caller holds one for exactly this id
/// (ADR-26-6-01 Amendment 1, captures 31–35). `CancelTaskRequest` defines
/// `metadata`; `GetTaskRequest` does not, and a peer that ignores or rejects
/// the undefined member answers through the ordinary error path. The caller
/// passes a capability only for the id of the message it sent, so a foreign or
/// server-assigned id never carries one.
pub fn task_params(task_id: &str, capability: Option<&str>) -> Value {
    let mut params = json!({ "id": task_id });
    if let Some(capability) = capability {
        params["metadata"] = json!({ super::ITEM_CAPABILITY_METADATA_KEY: capability });
    }
    params
}

/// Inbound `SendMessage` params, translated for the shared dispatch.
#[derive(Debug, Clone, PartialEq)]
pub struct SendParams {
    /// `{ "message": … }` in the 0.3 shape the existing operation reads.
    pub legacy_params: Value,
    pub return_immediately: bool,
}

pub fn decode_send_params(params: &Value) -> Result<SendParams, A2aError> {
    let source = object(params, "send params")?;
    let native_message = source
        .get("message")
        .ok_or_else(|| malformed("send params have no message"))?;
    let return_immediately = match source.get("configuration") {
        None | Some(Value::Null) => false,
        Some(configuration) => {
            match object(configuration, "configuration")?.get("returnImmediately") {
                None => false,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => return Err(malformed("returnImmediately is not a boolean")),
            }
        }
    };
    Ok(SendParams {
        legacy_params: json!({ "message": message_from_native(native_message)? }),
        return_immediately,
    })
}

/// The task id of an inbound `GetTask` / `CancelTask`.
pub fn decode_task_id(params: &Value) -> Result<&str, A2aError> {
    identity(object(params, "task params")?, "id", "task params")
}

/// The raw item-capability carrier of an inbound `GetTask` / `CancelTask`:
/// `params.metadata["x-rustain-item-capability"]` (ADR-26-6-01 Amendment 1).
/// An absent or `null` `metadata`, or an absent member, is `None`; a
/// `metadata` that is not an object is refused, exactly like the legacy
/// `tasks/get` and `tasks/cancel`. The value stays raw: the one capability
/// parser and the one scope check decide what it means.
pub fn decode_task_capability(params: &Value) -> Result<Option<&Value>, A2aError> {
    match object(params, "task params")?.get("metadata") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(metadata)) => Ok(metadata.get(super::ITEM_CAPABILITY_METADATA_KEY)),
        Some(_) => Err(malformed("task params metadata is not an object")),
    }
}

// ── errors and responses ────────────────────────────────────────────────────

/// What a native error means to a caller. Open: the code space is not closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    TaskNotFound,
    VersionNotSupported,
    MethodNotFound,
    Other(i64),
}

pub const fn classify_error(code: i64) -> ErrorKind {
    match code {
        CODE_TASK_NOT_FOUND => ErrorKind::TaskNotFound,
        CODE_VERSION_NOT_SUPPORTED => ErrorKind::VersionNotSupported,
        CODE_METHOD_NOT_FOUND => ErrorKind::MethodNotFound,
        other => ErrorKind::Other(other),
    }
}

/// The closed set of `ErrorInfo.reason` values this codec understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorReason {
    TaskNotFound,
    VersionNotSupported,
}

impl ErrorReason {
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::TaskNotFound => "TASK_NOT_FOUND",
            Self::VersionNotSupported => "VERSION_NOT_SUPPORTED",
        }
    }
}

/// Read the optional `error.data` of a native error. Only the closed reason
/// set is returned; anything else (including peer-authored text) is dropped,
/// and the result grants no authority and is never shown to an operator.
pub fn error_reason(data: Option<&Value>) -> Option<ErrorReason> {
    let info = data?.as_array()?.first()?.as_object()?;
    if info.get("@type")?.as_str()? != ERROR_INFO_TYPE
        || info.get("domain")?.as_str()? != ERROR_DOMAIN
    {
        return None;
    }
    match info.get("reason")?.as_str()? {
        "TASK_NOT_FOUND" => Some(ErrorReason::TaskNotFound),
        "VERSION_NOT_SUPPORTED" => Some(ErrorReason::VersionNotSupported),
        _ => None,
    }
}

/// A native error object, with the `ErrorInfo` data the SDK attaches for
/// -32001 and -32009 (captures 07, 11, 12).
pub fn error_object(
    code: i64,
    message: impl Into<String>,
    reason: Option<ErrorReason>,
) -> JsonRpcError {
    JsonRpcError {
        code,
        message: message.into(),
        data: reason.map(|reason| {
            json!([{
                "@type": ERROR_INFO_TYPE,
                "reason": reason.as_wire(),
                "domain": ERROR_DOMAIN,
                "metadata": {},
            }])
        }),
    }
}

/// Demux a native response body against the request id. Stricter than the
/// 0.3 demux: `jsonrpc` must be `"2.0"` and exactly one of `result` and
/// `error` must be present, so an ambiguous reply is never read as success.
pub fn parse_response(raw: &str, expected_id: u64) -> Result<Value, A2aError> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| malformed(format!("not JSON-RPC: {error}")))?;
    let source = object(&value, "response")?;
    if source.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(malformed("response is not JSON-RPC 2.0"));
    }
    if source.contains_key("result") == source.contains_key("error") {
        return Err(malformed(
            "response must carry exactly one of result and error",
        ));
    }
    super::jsonrpc::parse_response(raw, expected_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::a2a::lifecycle::TaskSnapshot;
    use crate::adapters::a2a::test_fixtures::v1_capture;

    fn response(name: &str) -> Value {
        serde_json::from_str(&v1_capture(name).response_body).expect("captured response is JSON")
    }

    fn result(name: &str) -> Value {
        response(name)["result"].clone()
    }

    fn request_params(name: &str) -> Value {
        let request: Value =
            serde_json::from_str(&v1_capture(name).request_body).expect("captured request");
        request["params"].clone()
    }

    fn sent_task(name: &str) -> Value {
        match decode_send_result(&result(name)).expect("captured send result decodes") {
            SendOutcome::Task(task) => task,
            SendOutcome::Message(_) => panic!("capture {name} is not a task"),
        }
    }

    #[test]
    fn the_eight_captured_states_map_to_their_lifecycle_meaning() {
        // Sends (captures 03, 06, 14, 26–28) and bare get/cancel results (04,
        // 05, 15, 16), each consumed by the one lifecycle snapshot parser.
        let tasks = [
            (sent_task("03-send-input"), A2aTaskState::InputRequired),
            (sent_task("06-send-completed"), A2aTaskState::Completed),
            (sent_task("14-working"), A2aTaskState::Submitted),
            (sent_task("26-auth"), A2aTaskState::AuthRequired),
            (sent_task("27-reject"), A2aTaskState::Rejected),
            (sent_task("28-fail"), A2aTaskState::Failed),
            (
                decode_task_result(&result("04-get-input")).unwrap(),
                A2aTaskState::InputRequired,
            ),
            (
                decode_task_result(&result("15-get-working")).unwrap(),
                A2aTaskState::Working,
            ),
            (
                decode_task_result(&result("05-cancel-input")).unwrap(),
                A2aTaskState::Canceled,
            ),
            (
                decode_task_result(&result("16-cancel-working")).unwrap(),
                A2aTaskState::Canceled,
            ),
        ];
        for (task, expected) in tasks {
            let snapshot = TaskSnapshot::from_result(task).expect("lifecycle consumes the task");
            assert_eq!(snapshot.state, expected);
            assert!(!snapshot.id.is_empty() && snapshot.context_id.is_some());
        }
    }

    #[test]
    fn a_task_keeps_its_server_assigned_identity_and_history() {
        let task = sent_task("03-send-input");
        assert_eq!(task["id"], "46812762-adee-4cb4-a058-811ed7e35909");
        assert_eq!(task["contextId"], "86950ca7-03a3-4a4f-9762-e6b4b6ad3f99");
        assert_eq!(task["history"][0]["role"], "user");
        assert_eq!(
            task["history"][0]["parts"][0],
            json!({"kind": "text", "text": "hold"})
        );
    }

    #[test]
    fn a_message_result_is_an_answer_never_a_task() {
        let SendOutcome::Message(message) = decode_send_result(&result("29-answer")).unwrap()
        else {
            panic!("capture 29 answers with a message");
        };
        assert_eq!(message["role"], "agent");
        assert_eq!(message["parts"][0]["text"], "answer");
        assert!(message.get("taskId").is_none() && message.get("status").is_none());
    }

    #[test]
    fn a_send_result_is_exactly_one_arm_of_the_native_shape() {
        let task = result("06-send-completed")["task"].clone();
        let message = result("29-answer")["message"].clone();
        let refused = [
            json!({"task": task, "message": message}),
            json!({}),
            json!({"task": task, "extra": 1}),
            result("04-get-input"),     // a bare task under a send
            result("10-v03-completed"), // the 0.3 bare task
            result("17-v03-input"),
        ];
        for bad in refused {
            assert!(
                matches!(
                    decode_send_result(&bad),
                    Err(A2aError::MalformedResponse { .. })
                ),
                "{bad} must not decode"
            );
        }
    }

    #[test]
    fn get_and_cancel_decode_only_a_bare_native_task() {
        assert!(decode_task_result(&result("04-get-input")).is_ok());
        assert!(decode_task_result(&result("06-send-completed")).is_err());
        assert!(decode_task_result(&result("29-answer")).is_err());
        assert!(decode_task_result(&result("18-v03-get")).is_err());
        assert!(decode_task_result(&result("19-v03-cancel")).is_err());
    }

    #[test]
    fn captured_tasks_round_trip_through_both_translations() {
        for name in [
            "03-send-input",
            "06-send-completed",
            "14-working",
            "26-auth",
            "28-fail",
        ] {
            let native = result(name)["task"].clone();
            let legacy = task_from_native(&native).unwrap();
            assert_eq!(task_to_native(&legacy).unwrap(), native, "{name}");
        }
        let native = result("29-answer")["message"].clone();
        let legacy = message_from_native(&native).unwrap();
        assert_eq!(message_to_native(&legacy).unwrap(), native);
    }

    #[test]
    fn other_dialect_unknown_or_malformed_tasks_are_refused() {
        let good = result("04-get-input");
        let with = |edit: &dyn Fn(&mut Value)| {
            let mut task = good.clone();
            edit(&mut task);
            task_from_native(&task)
        };
        for spelling in [
            "input-required",
            "inputRequired",
            "TASK_STATE_UNSPECIFIED",
            "TASK_STATE_BOGUS",
            "",
        ] {
            let error = with(&|task| task["status"]["state"] = spelling.into()).unwrap_err();
            assert!(
                matches!(error, A2aError::UnknownTaskState { .. }),
                "{spelling}"
            );
        }
        let malformed: Vec<Box<dyn Fn(&mut Value)>> = vec![
            Box::new(|task| task["kind"] = "task".into()),
            Box::new(|task| drop(task.as_object_mut().unwrap().remove("id"))),
            Box::new(|task| task["id"] = "".into()),
            Box::new(|task| task["contextId"] = 7.into()),
            Box::new(|task| drop(task.as_object_mut().unwrap().remove("status"))),
            Box::new(|task| task["history"] = "none".into()),
            Box::new(|task| task["metadata"] = "text".into()),
            Box::new(|task| task["history"][0]["role"] = "user".into()),
            Box::new(|task| task["history"][0]["role"] = "ROLE_UNSPECIFIED".into()),
            Box::new(|task| task["history"][0]["kind"] = "message".into()),
            Box::new(|task| task["history"][0]["messageId"] = "".into()),
            Box::new(|task| task["history"][0]["parts"][0]["kind"] = "text".into()),
            Box::new(|task| task["history"][0]["parts"][0]["data"] = 1.into()),
            Box::new(|task| task["history"][0]["parts"] = json!([{}])),
        ];
        for edit in &malformed {
            assert!(with(edit.as_ref()).is_err());
        }
    }

    #[test]
    fn data_and_file_parts_translate_both_ways() {
        let native = json!({"messageId": "m", "role": "ROLE_AGENT", "parts": [
            {"data": {"k": [1, 2]}},
            {"raw": "aGk=", "filename": "a.txt", "mediaType": "text/plain"},
            {"url": "https://example.test/a", "metadata": {"m": 1}},
        ]});
        let legacy = message_from_native(&native).unwrap();
        assert_eq!(
            legacy["parts"][0],
            json!({"kind": "data", "data": {"k": [1, 2]}})
        );
        assert_eq!(
            legacy["parts"][1],
            json!({"kind": "file", "file": {"bytes": "aGk=", "name": "a.txt", "mimeType": "text/plain"}})
        );
        assert_eq!(message_to_native(&legacy).unwrap(), native);
    }

    fn legacy_params(id: &str, text: &str) -> Value {
        json!({"message": {"kind": "message", "messageId": id, "role": "user",
            "parts": [{"kind": "text", "text": text}]}})
    }

    #[test]
    fn built_requests_match_the_captured_request_bytes() {
        assert_eq!(
            send_message_params(&legacy_params("capture-14", "wait"), true).unwrap(),
            request_params("14-working")
        );
        assert_eq!(
            send_message_params(&legacy_params("capture-3", "hold"), false).unwrap(),
            request_params("03-send-input")
        );
        assert_eq!(
            task_params("46812762-adee-4cb4-a058-811ed7e35909", None),
            request_params("04-get-input")
        );
        assert_eq!(
            task_params("46812762-adee-4cb4-a058-811ed7e35909", None),
            request_params("05-cancel-input")
        );
        // The capability carrier, byte for byte the captured requests 32 and 33.
        let capability = "Zm9yLWZpeHR1cmUtb25seS1ub3QtYS1yZWFsLWNhcGFiaWw";
        let task = "facc0ac1-e32c-445f-bb5a-2e6dff96c5c9";
        assert_eq!(
            task_params(task, Some(capability)),
            request_params("32-get-with-metadata")
        );
        assert_eq!(
            task_params(task, Some(capability)),
            request_params("33-cancel-with-metadata")
        );
    }

    #[test]
    fn captured_requests_decode_for_the_shared_dispatch() {
        let immediate = decode_send_params(&request_params("14-working")).unwrap();
        assert!(immediate.return_immediately);
        assert_eq!(immediate.legacy_params, legacy_params("capture-14", "wait"));
        let blocking = decode_send_params(&request_params("03-send-input")).unwrap();
        assert!(!blocking.return_immediately);
        assert_eq!(
            decode_task_id(&request_params("04-get-input")).unwrap(),
            "46812762-adee-4cb4-a058-811ed7e35909"
        );
        for bad in [
            json!({"message": {"messageId": "m", "role": "ROLE_USER", "parts": [{"text": "x"}]},
                "configuration": {"returnImmediately": "yes"}}),
            json!({"message": {"messageId": "m", "role": "user", "parts": [{"text": "x"}]}}),
            json!({"configuration": {}}),
        ] {
            assert!(decode_send_params(&bad).is_err(), "{bad}");
        }
        assert!(decode_task_id(&json!({"id": ""})).is_err());
        assert!(decode_task_id(&json!({"taskId": "x"})).is_err());
    }

    #[test]
    fn captured_errors_keep_their_distinct_meanings() {
        let cases = [
            (
                "07-get-missing",
                7,
                ErrorKind::TaskNotFound,
                Some(ErrorReason::TaskNotFound),
            ),
            (
                "11-unknown-version",
                11,
                ErrorKind::VersionNotSupported,
                Some(ErrorReason::VersionNotSupported),
            ),
            (
                "12-no-version",
                12,
                ErrorKind::VersionNotSupported,
                Some(ErrorReason::VersionNotSupported),
            ),
            ("08-v03-to-v1", 8, ErrorKind::MethodNotFound, None),
            ("09-v1-to-v03", 9, ErrorKind::MethodNotFound, None),
            ("13-v03-explicit", 13, ErrorKind::MethodNotFound, None),
        ];
        for (name, id, kind, reason) in cases {
            let body = v1_capture(name).response_body;
            let A2aError::JsonRpc { code, .. } = parse_response(&body, id).unwrap_err() else {
                panic!("{name} is a JSON-RPC error");
            };
            assert_eq!(classify_error(code), kind, "{name}");
            assert_eq!(
                error_reason(response(name)["error"].get("data")),
                reason,
                "{name}"
            );
        }
        let captured = response("07-get-missing")["error"].clone();
        let built = error_object(-32001, "Task not found", Some(ErrorReason::TaskNotFound));
        assert_eq!(serde_json::to_value(built).unwrap(), captured);
    }

    #[test]
    fn error_data_never_grants_more_than_the_closed_reason_set() {
        let info = |reason: &str, domain: &str| json!([{"@type": ERROR_INFO_TYPE, "reason": reason, "domain": domain, "metadata": {}}]);
        assert_eq!(
            error_reason(Some(&info("TASK_NOT_FOUND", "a2a-protocol.org"))),
            Some(ErrorReason::TaskNotFound)
        );
        assert_eq!(
            error_reason(Some(&info("TASK_NOT_FOUND", "peer.example"))),
            None
        );
        assert_eq!(
            error_reason(Some(&info("YOU_MAY_PROCEED", "a2a-protocol.org"))),
            None
        );
        assert_eq!(
            error_reason(Some(&json!({"reason": "TASK_NOT_FOUND"}))),
            None
        );
        assert_eq!(error_reason(None), None);
    }

    #[test]
    fn a_response_must_be_unambiguous_json_rpc_for_the_request() {
        let completed = v1_capture("06-send-completed").response_body;
        assert!(parse_response(&completed, 6).is_ok());
        assert!(matches!(
            parse_response(&completed, 7),
            Err(A2aError::CorrelationMismatch { expected: 7, .. })
        ));
        for bad in [
            r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32001,"message":"m"}}"#,
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"id":1,"result":{}}"#,
            r#"{"jsonrpc":"1.0","id":1,"result":{}}"#,
            "[]",
        ] {
            assert!(
                matches!(
                    parse_response(bad, 1),
                    Err(A2aError::MalformedResponse { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn every_domain_state_has_a_native_spelling_that_maps_back() {
        for state in RapTaskState::R1_STATES {
            let wire = rap_to_wire(state);
            assert_eq!(state_from_wire(wire).unwrap().to_rap(), Some(state));
            assert_eq!(state_to_wire(state_from_wire(wire).unwrap()).unwrap(), wire);
        }
        assert!(state_to_wire(A2aTaskState::Unknown).is_err());
    }
}
