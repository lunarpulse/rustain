//! The one-shot language-server client (Story 23.12).
//!
//! One exchange over a private stdio pair: `initialize` (no workspace folders, no dynamic
//! registration; a project root and initialization options only from a fixed template, see
//! [`Setup`]), `initialized`, readiness proof when the setup demands it, one `textDocument/didOpen`
//! of the admitted document and one pull request, `textDocument/diagnostic`,
//! for that document. Only the correlated reply to that request is a result.
//! Anything else the server sends — notifications, `publishDiagnostics` for any
//! document, related documents, logs — is dropped unread. A server that does not
//! advertise pull diagnostics cannot give an attributable completion, so the
//! check is unsupported rather than guessed from silence or a quiet period.
//! Server-initiated requests are answered, never acted on: no configuration, no
//! workspace folders, no file reads, no edits.

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};

use super::frame::{self, Budget, FrameError};

const INITIALIZE_ID: i64 = 1;
const DIAGNOSTIC_ID: i64 = 2;
const METHOD_NOT_FOUND: i64 = -32601;

/// The one document the server is shown.
pub(super) struct Document<'a> {
    pub uri: &'a str,
    pub language_id: &'a str,
    pub text: &'a str,
}

/// What a registered `initialization` kind adds to the exchange. Built by the host from fixed
/// templates, never from registry text. Without it the exchange is the bare protocol.
#[derive(Default)]
pub(super) struct Setup {
    /// `rootUri`: the private directory that holds the document.
    pub root_uri: Option<String>,
    /// `initializationOptions`.
    pub options: Option<Value>,
    /// When set, the server must prove it loaded the project (`experimental/serverStatus`
    /// with `quiescent: true` and `health: "ok"`) before this instant; the pull is not sent
    /// before that proof, and never proving it is a failure, never a clean result.
    pub ready_by: Option<tokio::time::Instant>,
}

/// One diagnostic about the document, reduced to the fields the result carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Finding {
    /// Zero-based, as the server sent it.
    pub line: u32,
    pub character: u32,
    pub severity: Option<u8>,
    pub source: Option<String>,
    pub code: Option<String>,
    pub message: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClientError {
    /// The server ended its output before the reply.
    Closed,
    /// A pipe failed.
    Io,
    /// The server does not advertise pull diagnostics.
    Unsupported,
    /// The server answered a request with an error.
    ServerError,
    /// A frame, the exchange or the message count exceeded its limit.
    TooLarge,
    /// The reply is malformed, uncorrelated or not a complete report.
    Invalid(&'static str),
    /// The server did not prove, in time, that it loaded the project in a healthy state.
    NotReady,
}

impl From<FrameError> for ClientError {
    fn from(error: FrameError) -> Self {
        match error {
            FrameError::Closed => Self::Closed,
            FrameError::Malformed => Self::Invalid("malformed message"),
            FrameError::TooLarge => Self::TooLarge,
            FrameError::Io => Self::Io,
        }
    }
}

async fn send<W: AsyncWrite + Unpin>(writer: &mut W, message: Value) -> Result<(), ClientError> {
    frame::write_message(writer, &message)
        .await
        .map_err(|_| ClientError::Io)
}

fn initialize_params(setup: &Setup) -> Value {
    let mut params = json!({
        "processId": null,
        "clientInfo": { "name": "rustain" },
        "rootUri": setup.root_uri,
        "workspaceFolders": null,
        "capabilities": {
            "textDocument": {
                "synchronization": { "dynamicRegistration": false },
                "diagnostic": {
                    "dynamicRegistration": false,
                    "relatedDocumentSupport": false
                },
                "publishDiagnostics": {
                    "relatedInformation": false,
                    "versionSupport": false
                }
            },
            "workspace": {
                "configuration": false,
                "workspaceFolders": false,
                "didChangeWatchedFiles": { "dynamicRegistration": false }
            }
        }
    });
    if setup.ready_by.is_some() {
        params["capabilities"]["experimental"] = json!({ "serverStatusNotification": true });
    }
    if let Some(options) = &setup.options {
        params["initializationOptions"] = options.clone();
    }
    params
}

/// Answer a server-initiated request without acting on it.
async fn answer_request<W: AsyncWrite + Unpin>(
    writer: &mut W,
    method: &str,
    id: &Value,
) -> Result<(), ClientError> {
    if !(id.is_number() || id.is_string()) {
        return Err(ClientError::Invalid("request with an unusable id"));
    }
    let reply = if matches!(
        method,
        "client/registerCapability"
            | "client/unregisterCapability"
            | "window/workDoneProgress/create"
    ) {
        json!({ "jsonrpc": "2.0", "id": id, "result": null })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": METHOD_NOT_FOUND, "message": "not supported by this client" }
        })
    };
    send(writer, reply).await
}

/// One classified server message.
enum Event {
    Notification(Value),
    Response(Value),
}

/// Read the next message, validate its shape and answer server requests on the way.
async fn next_event<R, W>(
    reader: &mut R,
    writer: &mut W,
    budget: &mut Budget,
) -> Result<Event, ClientError>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let message = frame::read_message(reader, budget).await?;
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(ClientError::Invalid("not a JSON-RPC 2.0 message"));
        }
        // A present but non-string `method`, or a message that is both a call and a reply,
        // is malformed: it must never be read as a plain response.
        let method = match message.get("method") {
            None => None,
            Some(Value::String(method)) => Some(method.as_str()),
            Some(_) => return Err(ClientError::Invalid("a method that is not a string")),
        };
        match (method, message.get("id")) {
            (Some(_), _) if message.get("result").is_some() || message.get("error").is_some() => {
                return Err(ClientError::Invalid("a request that carries a reply"));
            }
            (Some(method), Some(request_id)) => answer_request(writer, method, request_id).await?,
            (Some(_), None) => return Ok(Event::Notification(message)),
            (None, Some(_)) => {
                // Exactly one of `result` and `error`.
                if message.get("result").is_some() == message.get("error").is_some() {
                    return Err(ClientError::Invalid("reply to a request that was not made"));
                }
                return Ok(Event::Response(message));
            }
            (None, None) => return Err(ClientError::Invalid("unrecognized message")),
        }
    }
}

/// Read until the reply to request `id`, answering server requests on the way. Notifications —
/// logs, progress, telemetry, any publishDiagnostics — are data about nothing this client asked
/// for and are dropped.
async fn reply_to<R, W>(
    reader: &mut R,
    writer: &mut W,
    budget: &mut Budget,
    id: i64,
) -> Result<Value, ClientError>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        match next_event(reader, writer, budget).await? {
            Event::Notification(_) => {}
            Event::Response(message) => {
                if message.get("id").and_then(Value::as_i64) == Some(id) {
                    return Ok(message);
                }
                return Err(ClientError::Invalid("reply to a request that was not made"));
            }
        }
    }
}

/// Wait for the server's proof that it loaded the project: an `experimental/serverStatus`
/// notification with `quiescent: true`. Anything but `health: "ok"` there, or no such
/// notification before `ready_by`, is [`ClientError::NotReady`].
async fn await_ready<R, W>(
    reader: &mut R,
    writer: &mut W,
    budget: &mut Budget,
    ready_by: tokio::time::Instant,
) -> Result<(), ClientError>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let event = tokio::time::timeout_at(ready_by, next_event(reader, writer, budget))
            .await
            .map_err(|_| ClientError::NotReady)??;
        match event {
            Event::Notification(message) => {
                if message.get("method").and_then(Value::as_str)
                    != Some("experimental/serverStatus")
                {
                    continue;
                }
                let params = message.get("params");
                let quiescent = params
                    .and_then(|p| p.get("quiescent"))
                    .and_then(Value::as_bool);
                if quiescent == Some(true) {
                    let health = params.and_then(|p| p.get("health")).and_then(Value::as_str);
                    return if health == Some("ok") {
                        Ok(())
                    } else {
                        Err(ClientError::NotReady)
                    };
                }
            }
            Event::Response(_) => {
                return Err(ClientError::Invalid("reply to a request that was not made"));
            }
        }
    }
}

fn result_of(reply: &Value) -> Result<&Value, ClientError> {
    if reply.get("error").is_some() {
        return Err(ClientError::ServerError);
    }
    reply
        .get("result")
        .ok_or(ClientError::Invalid("reply without a result"))
}

fn position(value: &Value) -> Option<(u32, u32)> {
    let line = u32::try_from(value.get("line")?.as_u64()?).ok()?;
    let character = u32::try_from(value.get("character")?.as_u64()?).ok()?;
    Some((line, character))
}

fn parse_finding(item: &Value) -> Result<Finding, ClientError> {
    let invalid = || ClientError::Invalid("a diagnostic is malformed");
    // Both ends of the range are mandatory.
    let (line, character) = item
        .pointer("/range/start")
        .and_then(position)
        .ok_or_else(invalid)?;
    item.pointer("/range/end")
        .and_then(position)
        .ok_or_else(invalid)?;
    let message = match item.get("message") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(markup)) => markup
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    let severity = item
        .get("severity")
        .and_then(Value::as_u64)
        .and_then(|severity| u8::try_from(severity).ok())
        .filter(|severity| (1..=4).contains(severity));
    let code = match item.get("code") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    };
    let source = item
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(Finding {
        line,
        character,
        severity,
        source,
        code,
        message,
    })
}

/// The findings of a complete (`full`) pull report; related documents are never read.
fn parse_report(result: &Value) -> Result<Vec<Finding>, ClientError> {
    if result.get("kind").and_then(Value::as_str) != Some("full") {
        return Err(ClientError::Invalid("not a complete diagnostic report"));
    }
    result
        .get("items")
        .and_then(Value::as_array)
        .ok_or(ClientError::Invalid("a report without items"))?
        .iter()
        .map(parse_finding)
        .collect()
}

/// Run the whole exchange for `document`. Returns the findings of a completed
/// check, which may be empty only when the server positively reported none.
pub(super) async fn check_document<R, W>(
    reader: R,
    writer: &mut W,
    document: &Document<'_>,
    setup: &Setup,
) -> Result<Vec<Finding>, ClientError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::with_capacity(8 * 1024, reader);
    let mut budget = Budget::default();

    send(
        writer,
        json!({
            "jsonrpc": "2.0",
            "id": INITIALIZE_ID,
            "method": "initialize",
            "params": initialize_params(setup)
        }),
    )
    .await?;
    let reply = reply_to(&mut reader, writer, &mut budget, INITIALIZE_ID).await?;
    match result_of(&reply)?.pointer("/capabilities/diagnosticProvider") {
        // `DiagnosticOptions` requires both booleans; a provider without them is malformed,
        // never a clean "no diagnostics".
        Some(Value::Object(options)) => {
            let boolean = |key: &str| options.get(key).is_some_and(Value::is_boolean);
            if !(boolean("interFileDependencies") && boolean("workspaceDiagnostics")) {
                return Err(ClientError::Invalid("a malformed diagnostic provider"));
            }
        }
        _ => return Err(ClientError::Unsupported),
    }

    send(
        writer,
        json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    )
    .await?;
    if let Some(ready_by) = setup.ready_by {
        await_ready(&mut reader, writer, &mut budget, ready_by).await?;
    }
    send(
        writer,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": {
                "uri": document.uri,
                "languageId": document.language_id,
                "version": 1,
                "text": document.text
            } }
        }),
    )
    .await?;
    send(
        writer,
        json!({
            "jsonrpc": "2.0",
            "id": DIAGNOSTIC_ID,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": document.uri } }
        }),
    )
    .await?;
    let reply = reply_to(&mut reader, writer, &mut budget, DIAGNOSTIC_ID).await?;
    parse_report(result_of(&reply)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, split};

    const URI: &str = "file:///private/document.rs";

    fn document(text: &str) -> Document<'_> {
        Document {
            uri: URI,
            language_id: "rust",
            text,
        }
    }

    fn capabilities(provider: Value) -> Value {
        json!({ "capabilities": { "diagnosticProvider": provider } })
    }

    /// A well-formed `DiagnosticOptions`.
    fn pull() -> Value {
        json!({ "interFileDependencies": false, "workspaceDiagnostics": false })
    }

    fn reply(id: &Value, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    /// A server that offers pull diagnostics and answers each report from `report`,
    /// which sees the text the client opened.
    fn pull_server(
        report: impl Fn(&str) -> Value + Send + 'static,
    ) -> impl FnMut(&Value) -> Vec<Value> + Send + 'static {
        let mut text = String::new();
        move |message| match message.get("method").and_then(Value::as_str) {
            Some("initialize") => vec![reply(&message["id"], capabilities(pull()))],
            Some("textDocument/didOpen") => {
                text = message["params"]["textDocument"]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                Vec::new()
            }
            Some("textDocument/diagnostic") => vec![reply(&message["id"], report(&text))],
            _ => Vec::new(),
        }
    }

    /// Serve `respond` on the far end of a pipe; resolves to everything the client sent.
    fn serve(
        io: DuplexStream,
        mut respond: impl FnMut(&Value) -> Vec<Value> + Send + 'static,
    ) -> tokio::task::JoinHandle<Vec<Value>> {
        tokio::spawn(async move {
            let (read, mut write) = split(io);
            let mut read = BufReader::new(read);
            let mut budget = Budget::default();
            let mut seen = Vec::new();
            while let Ok(message) = frame::read_message(&mut read, &mut budget).await {
                for out in respond(&message) {
                    if frame::write_message(&mut write, &out).await.is_err() {
                        break;
                    }
                }
                seen.push(message);
            }
            seen
        })
    }

    async fn run(
        text: &str,
        respond: impl FnMut(&Value) -> Vec<Value> + Send + 'static,
    ) -> (Result<Vec<Finding>, ClientError>, Vec<Value>) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let server = serve(server, respond);
        let (read, mut write) = split(client);
        let outcome = check_document(read, &mut write, &document(text), &Setup::default()).await;
        drop(write);
        (outcome, server.await.unwrap())
    }

    fn errors_for_bad(text: &str) -> Value {
        if text.contains("BAD") {
            json!({ "kind": "full", "items": [{
                "range": { "start": { "line": 2, "character": 4 }, "end": { "line": 2, "character": 7 } },
                "severity": 1,
                "code": "E0425",
                "source": "rustc",
                "message": "cannot find value `BAD` in this scope"
            }] })
        } else {
            json!({ "kind": "full", "items": [] })
        }
    }

    #[tokio::test]
    async fn bad_then_fixed_gives_a_finding_then_an_explicit_empty_report() {
        let (bad, _) = run("let x = BAD;", pull_server(errors_for_bad)).await;
        let findings = bad.unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].line, 2);
        assert_eq!(findings[0].severity, Some(1));
        assert_eq!(findings[0].code.as_deref(), Some("E0425"));
        let (fixed, _) = run("let x = 1;", pull_server(errors_for_bad)).await;
        assert_eq!(
            fixed,
            Ok(Vec::new()),
            "a full report with no items is the clean result"
        );
    }

    #[tokio::test]
    async fn the_client_sends_one_document_and_nothing_about_a_workspace() {
        let (outcome, sent) = run("let x = 1;", pull_server(errors_for_bad)).await;
        outcome.unwrap();
        let methods: Vec<&str> = sent.iter().map(|m| m["method"].as_str().unwrap()).collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "initialized",
                "textDocument/didOpen",
                "textDocument/diagnostic"
            ]
        );
        let init = &sent[0]["params"];
        assert!(init["rootUri"].is_null() && init["workspaceFolders"].is_null());
        assert_eq!(init["capabilities"]["workspace"]["configuration"], false);
        assert_eq!(sent[2]["params"]["textDocument"]["uri"], URI);
        assert_eq!(sent[2]["params"]["textDocument"]["text"], "let x = 1;");
        assert_eq!(sent[3]["params"]["textDocument"]["uri"], URI);
    }

    #[tokio::test]
    async fn related_locations_other_documents_and_stray_notifications_never_surface() {
        let respond = |_: &str| {
            json!({
                "kind": "full",
                "relatedDocuments": { "file:///neighbour.rs": { "kind": "full", "items": [{
                    "range": { "start": { "line": 0, "character": 0 } },
                    "message": "NEIGHBOUR-SECRET"
                }] } },
                "items": [{
                    "range": { "start": { "line": 0, "character": 0 },
                               "end": { "line": 0, "character": 1 } },
                    "message": "own finding",
                    "relatedInformation": [{
                        "location": { "uri": "file:///neighbour.rs",
                                      "range": { "start": { "line": 0, "character": 0 } } },
                        "message": "NEIGHBOUR-SECRET"
                    }],
                    "data": { "path": "/etc/passwd" }
                }]
            })
        };
        let mut inner = pull_server(respond);
        let noisy = move |message: &Value| {
            let mut out = inner(message);
            if message.get("method").and_then(Value::as_str) == Some("textDocument/didOpen") {
                out.push(
                    json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                    "params": { "uri": "file:///neighbour.rs", "diagnostics": [{
                        "range": { "start": { "line": 0, "character": 0 } },
                        "message": "NEIGHBOUR-SECRET" }] } }),
                );
                out.push(json!({ "jsonrpc": "2.0", "method": "window/logMessage",
                    "params": { "type": 1, "message": "NEIGHBOUR-SECRET" } }));
            }
            out
        };
        let (outcome, _) = run("x", noisy).await;
        let findings = outcome.unwrap();
        assert_eq!(findings.len(), 1);
        assert!(!format!("{findings:?}").contains("NEIGHBOUR-SECRET"));
        assert_eq!(findings[0].message, "own finding");
    }

    #[tokio::test]
    async fn server_requests_are_answered_and_never_acted_on() {
        let mut inner = pull_server(errors_for_bad);
        let asking = move |message: &Value| {
            let mut out = inner(message);
            if message.get("method").and_then(Value::as_str) == Some("initialize") {
                out.insert(
                    0,
                    json!({ "jsonrpc": "2.0", "id": "cfg", "method": "workspace/configuration",
                    "params": { "items": [{ "section": "x" }] } }),
                );
                out.insert(
                    1,
                    json!({ "jsonrpc": "2.0", "id": 77, "method": "client/registerCapability",
                    "params": { "registrations": [] } }),
                );
            }
            out
        };
        let (outcome, sent) = run("ok", asking).await;
        outcome.unwrap();
        let refusal = sent
            .iter()
            .find(|m| m["id"] == "cfg")
            .expect("configuration answered");
        assert_eq!(refusal["error"]["code"], METHOD_NOT_FOUND);
        assert!(
            refusal.get("result").is_none(),
            "no configuration is ever returned"
        );
        let accepted = sent
            .iter()
            .find(|m| m["id"] == 77)
            .expect("registration answered");
        assert!(accepted["result"].is_null() && accepted.get("error").is_none());
    }

    #[tokio::test]
    async fn a_server_without_pull_diagnostics_is_unsupported_not_clean() {
        for provider in [Value::Null, json!(true), Value::Bool(false), json!("yes")] {
            let respond = move |message: &Value| match message.get("method").and_then(Value::as_str)
            {
                Some("initialize") => vec![reply(&message["id"], capabilities(provider.clone()))],
                _ => Vec::new(),
            };
            let (outcome, _) = run("x", respond).await;
            assert_eq!(outcome, Err(ClientError::Unsupported));
        }
    }

    #[tokio::test]
    async fn a_malformed_diagnostic_provider_is_a_failure_not_a_clean_check() {
        for provider in [
            json!({}),
            json!({ "interFileDependencies": false }),
            json!({ "interFileDependencies": "no", "workspaceDiagnostics": false }),
            json!({ "workspaceDiagnostics": true }),
        ] {
            let respond = move |message: &Value| match message.get("method").and_then(Value::as_str)
            {
                Some("initialize") => vec![reply(&message["id"], capabilities(provider.clone()))],
                _ => Vec::new(),
            };
            let (outcome, _) = run("x", respond).await;
            assert!(
                matches!(outcome, Err(ClientError::Invalid(_))),
                "{outcome:?}"
            );
        }
    }

    #[tokio::test]
    async fn error_replies_wrong_ids_and_partial_reports_are_failures_not_clean() {
        let wrong_id = |message: &Value| match message.get("method").and_then(Value::as_str) {
            Some("initialize") => vec![reply(&json!(99), capabilities(pull()))],
            _ => Vec::new(),
        };
        assert!(matches!(
            run("x", wrong_id).await.0,
            Err(ClientError::Invalid(_))
        ));

        for (name, report) in [
            ("unchanged", json!({ "kind": "unchanged", "resultId": "1" })),
            ("missing items", json!({ "kind": "full" })),
            ("null result", Value::Null),
            (
                "missing position",
                json!({ "kind": "full", "items": [{ "message": "m" }] }),
            ),
            (
                "missing message",
                json!({ "kind": "full", "items": [{
                "range": { "start": { "line": 0, "character": 0 } } }] }),
            ),
        ] {
            let outcome = run("x", pull_server(move |_| report.clone())).await.0;
            assert!(
                matches!(outcome, Err(ClientError::Invalid(_))),
                "{name}: {outcome:?}"
            );
        }

        let erroring = |message: &Value| match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                vec![reply(&message["id"], capabilities(pull()))]
            }
            Some("textDocument/diagnostic") => vec![json!({ "jsonrpc": "2.0", "id": message["id"],
                "error": { "code": -32802, "message": "ServerCancelled" } })],
            _ => Vec::new(),
        };
        assert_eq!(run("x", erroring).await.0, Err(ClientError::ServerError));
    }

    #[tokio::test]
    async fn a_mistyped_method_is_malformed_not_a_response() {
        // The expected id and a full, empty result — but `method` is present and not a string.
        let sneaky = |message: &Value| match message.get("method").and_then(Value::as_str) {
            Some("initialize") => vec![reply(&message["id"], capabilities(pull()))],
            Some("textDocument/diagnostic") => vec![json!({
                "jsonrpc": "2.0", "id": message["id"], "method": 7,
                "result": { "kind": "full", "items": [] }
            })],
            _ => Vec::new(),
        };
        assert!(matches!(
            run("x", sneaky).await.0,
            Err(ClientError::Invalid(_))
        ));
        let both = |message: &Value| match message.get("method").and_then(Value::as_str) {
            Some("initialize") => vec![json!({ "jsonrpc": "2.0", "id": message["id"],
                "result": capabilities(pull()), "error": { "code": 1, "message": "m" } })],
            _ => Vec::new(),
        };
        assert!(matches!(
            run("x", both).await.0,
            Err(ClientError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn a_reply_to_something_never_asked_is_not_a_result() {
        let stray = |message: &Value| match message.get("method").and_then(Value::as_str) {
            Some("initialize") => vec![reply(&message["id"], capabilities(pull()))],
            Some("textDocument/diagnostic") => {
                vec![reply(&json!(3), json!({ "kind": "full", "items": [] }))]
            }
            _ => Vec::new(),
        };
        assert!(matches!(
            run("x", stray).await.0,
            Err(ClientError::Invalid(_))
        ));
    }

    /// A server that answers `initialize`, reads the diagnostic request, writes `last` and
    /// hangs up.
    async fn hang_up_after_request(io: DuplexStream, last: &'static [u8]) {
        use tokio::io::AsyncWriteExt as _;
        let (read, mut write) = split(io);
        let mut read = BufReader::new(read);
        let mut budget = Budget::default();
        loop {
            let message = frame::read_message(&mut read, &mut budget).await.unwrap();
            match message.get("method").and_then(Value::as_str) {
                Some("initialize") => {
                    let answer = reply(&message["id"], capabilities(pull()));
                    frame::write_message(&mut write, &answer).await.unwrap();
                }
                Some("textDocument/diagnostic") => break,
                _ => {}
            }
        }
        write.write_all(last).await.unwrap();
    }

    #[tokio::test]
    async fn a_closed_or_garbled_stream_is_a_failure_not_a_clean_check() {
        for (last, expected) in [
            (&b""[..], ClientError::Closed),
            (
                &b"Content-Length: nope\r\n\r\n"[..],
                ClientError::Invalid("malformed message"),
            ),
        ] {
            let (client, server) = tokio::io::duplex(64 * 1024);
            tokio::spawn(hang_up_after_request(server, last));
            let (read, mut write) = split(client);
            let outcome = check_document(read, &mut write, &document("x"), &Setup::default()).await;
            assert_eq!(outcome, Err(expected));
        }
    }

    #[tokio::test]
    async fn a_flood_of_notifications_ends_the_check_instead_of_buffering() {
        let mut inner = pull_server(errors_for_bad);
        let flooding = move |message: &Value| {
            if message.get("method").and_then(Value::as_str) == Some("textDocument/diagnostic") {
                return (0..frame::MAX_MESSAGES + 8)
                    .map(|n| {
                        json!({ "jsonrpc": "2.0", "method": "window/logMessage",
                        "params": { "type": 3, "message": format!("noise {n}") } })
                    })
                    .collect::<Vec<Value>>();
            }
            inner(message)
        };
        assert_eq!(run("BAD", flooding).await.0, Err(ClientError::TooLarge));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_server_never_produces_a_result_before_the_deadline() {
        let silent = |message: &Value| match message.get("method").and_then(Value::as_str) {
            Some("initialize") => vec![reply(&message["id"], capabilities(pull()))],
            _ => Vec::new(),
        };
        let (client, server) = tokio::io::duplex(64 * 1024);
        let _server = serve(server, silent);
        let (read, mut write) = split(client);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            check_document(read, &mut write, &document("x"), &Setup::default()),
        )
        .await;
        assert!(
            outcome.is_err(),
            "the deadline elapsed with no reply: {outcome:?}"
        );
    }

    fn status(health: &str, quiescent: bool) -> Value {
        json!({ "jsonrpc": "2.0", "method": "experimental/serverStatus",
            "params": { "health": health, "quiescent": quiescent } })
    }

    /// A pull server that answers `initialized` with `statuses`.
    fn project_server(statuses: Vec<Value>) -> impl FnMut(&Value) -> Vec<Value> + Send + 'static {
        let mut inner = pull_server(errors_for_bad);
        move |message| {
            if message.get("method").and_then(Value::as_str) == Some("initialized") {
                return statuses.clone();
            }
            inner(message)
        }
    }

    async fn run_project(
        text: &str,
        respond: impl FnMut(&Value) -> Vec<Value> + Send + 'static,
        ready_in: std::time::Duration,
    ) -> (Result<Vec<Finding>, ClientError>, Vec<Value>) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let server = serve(server, respond);
        let (read, mut write) = split(client);
        let setup = Setup {
            root_uri: Some("file:///private".into()),
            options: Some(json!({ "linkedProjects": [] })),
            ready_by: Some(tokio::time::Instant::now() + ready_in),
        };
        let outcome = check_document(read, &mut write, &document(text), &setup).await;
        drop(write);
        (outcome, server.await.unwrap())
    }

    #[tokio::test]
    async fn the_pull_waits_for_a_healthy_quiescent_server_and_the_setup_is_sent() {
        let respond = project_server(vec![status("ok", false), status("ok", true)]);
        let (outcome, sent) =
            run_project("let x = BAD;", respond, std::time::Duration::from_secs(5)).await;
        assert_eq!(outcome.unwrap().len(), 1);
        let methods: Vec<&str> = sent.iter().map(|m| m["method"].as_str().unwrap()).collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "initialized",
                "textDocument/didOpen",
                "textDocument/diagnostic"
            ],
            "nothing is opened or pulled before the proof"
        );
        let init = &sent[0]["params"];
        assert_eq!(init["rootUri"], "file:///private");
        assert_eq!(
            init["capabilities"]["experimental"]["serverStatusNotification"],
            true
        );
        assert_eq!(
            init["initializationOptions"],
            json!({ "linkedProjects": [] })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_never_proves_readiness_is_a_failure_not_a_clean_check() {
        let respond = project_server(vec![status("ok", false)]);
        let (outcome, sent) =
            run_project("let x = 1;", respond, std::time::Duration::from_secs(9)).await;
        assert_eq!(outcome, Err(ClientError::NotReady));
        assert!(
            sent.iter()
                .all(|m| m["method"] != "textDocument/diagnostic"),
            "no pull is sent without the proof"
        );
    }

    #[tokio::test]
    async fn an_unhealthy_quiescent_server_is_not_ready() {
        for health in ["error", "warning"] {
            let respond = project_server(vec![status(health, true)]);
            let (outcome, _) =
                run_project("let x = 1;", respond, std::time::Duration::from_secs(5)).await;
            assert_eq!(outcome, Err(ClientError::NotReady), "{health}");
        }
    }
}
