#![cfg(all(unix, feature = "openai"))]
//! Story 23.6 (provider failover), ACP stdio front door: Verification item 1.
//!
//! The real `rustain acp` binary is the system under test, driven over genuine
//! newline-delimited JSON-RPC (`initialize` → `session/new` → `session/prompt`).
//! Two scripted loopback OpenAI-compatible providers (`primary`, `standby`) sit
//! behind a `[[failover.routes]]` table in the operator's user config; nothing
//! here constructs a route, plan or notice — every observation is a line the
//! child process wrote or a request a listener received.
//!
//! * Positive control: two sessions run concurrently. Session 1's first
//!   provider answers 503, so the standby answers; session 2's first provider
//!   answers normally. Asserted: one final answer chunk set per session (the
//!   switch advisory never contaminates answer text — it is an
//!   `agent_thought_chunk`), one stop reason each, request order (primary
//!   before standby, recorded by the listeners themselves), request counts at
//!   BOTH listeners, each credential only at its own listener, and session 2
//!   never sees session 1's advisory.
//! * Temporary throttle vs hard quota: a typed `rate_limit_error` 429 switches;
//!   an `insufficient_quota` 429 and a 401 do not — zero standby requests.
//! * A configured `[budget].daily_limit_usd` is not enforceable on this surface:
//!   the route is pinned and an otherwise eligible 503 reaches no alternative.
//!
//! Waits are bounded reads of real protocol output; no fixed sleeps. Offline:
//! loopback listeners only, distinct non-secret canary strings.

use crate::conformance_23_8_acp_trace::data_root_parent;

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const STEP: Duration = Duration::from_secs(30);
const CHAT: &str = "/v1/chat/completions";
const PRIMARY_MODEL: &str = "fo236-primary-model";
const STANDBY_MODEL: &str = "fo236-standby-model";
const KEY_PRIMARY: &str = "fo236-canary-credential-primary";
const KEY_STANDBY: &str = "fo236-canary-credential-standby";
const TAG_ONE: &str = "FO236-PROMPT-ONE";
const TAG_TWO: &str = "FO236-PROMPT-TWO";
const ANSWER_PRIMARY: &str = "FO236-ANSWER-FROM-PRIMARY";
const ANSWER_STANDBY: &str = "FO236-ANSWER-FROM-STANDBY";
const ADVISORY: &str = "Provider switch";

const QUOTA_BODY: &str = r#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"fo236 quota"}}"#;
const THROTTLE_BODY: &str =
    r#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"fo236 slow"}}"#;
const AUTH_BODY: &str = r#"{"error":{"type":"invalid_request_error","message":"fo236 auth"}}"#;
const UNAVAILABLE_BODY: &str = r#"{"error":{"message":"fo236 unavailable"}}"#;

#[derive(Clone)]
enum Reply {
    Answer(&'static str),
    Status {
        status: u16,
        body: &'static str,
        retry_after: Option<&'static str>,
    },
    /// The inner reply, delivered only after `millis` (a window to act in).
    Delayed(Box<Reply>, u64),
}

impl Reply {
    fn template(&self) -> ResponseTemplate {
        match self {
            Reply::Answer(text) => {
                let chunk = json!({"choices": [{"index": 0, "delta": {"content": text},
                    "finish_reason": null}]});
                let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
                let usage = json!({"choices": [], "usage": {"prompt_tokens": 3,
                    "completion_tokens": 2}});
                let body =
                    format!("data: {chunk}\n\ndata: {stop}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
                ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
            }
            Reply::Status {
                status,
                body,
                retry_after,
            } => {
                let mut template =
                    ResponseTemplate::new(*status).set_body_raw(*body, "application/json");
                if let Some(seconds) = retry_after {
                    template = template.insert_header("retry-after", *seconds);
                }
                template
            }
            Reply::Delayed(inner, millis) => {
                inner.template().set_delay(Duration::from_millis(*millis))
            }
        }
    }
}

/// Two listeners, one config, one shared order log.
struct Fx {
    root: tempfile::TempDir,
    data: tempfile::TempDir,
    primary: MockServer,
    standby: MockServer,
    /// `"<listener>:<tag>"` in the order the listeners answered.
    order: Arc<Mutex<Vec<String>>>,
}

impl Fx {
    async fn new(daily_limit: bool) -> Self {
        // Outside the system temp dir and outside the data dir (Story 23.1).
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let data = tempfile::tempdir_in(data_root_parent::data_root_parent()).unwrap();
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let primary = MockServer::start().await;
        let standby = MockServer::start().await;
        for server in [&primary, &standby] {
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
                .mount(server)
                .await;
        }
        let entry = |id: &str, model: &str, key_env: &str, server: &MockServer| {
            format!(
                "[provider.{id}]\nprovider_id = {id:?}\nkind = \"openai-compatible\"\n\
                 model_id = {model:?}\napi_key_env = {key_env:?}\nsupports_tools = true\n\
                 context_window = 200000\ndiscover_models = false\nbase_url = {:?}\n",
                format!("{}/v1", server.uri()),
            )
        };
        let mut config = format!("model = {PRIMARY_MODEL:?}\n");
        config.push_str(&entry(
            "primary",
            PRIMARY_MODEL,
            "FO236_KEY_PRIMARY",
            &primary,
        ));
        config.push_str(&entry(
            "standby",
            STANDBY_MODEL,
            "FO236_KEY_STANDBY",
            &standby,
        ));
        config.push_str(&format!(
            "[[failover.routes]]\nprovider = \"primary\"\nmodel = {PRIMARY_MODEL:?}\n\
             alternatives = [{{ provider = \"standby\", model = {STANDBY_MODEL:?} }}]\n"
        ));
        if daily_limit {
            config.push_str("[budget]\ndaily_limit_usd = 5.0\n");
        }
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        Self {
            root,
            data,
            primary,
            standby,
            order: Arc::default(),
        }
    }

    /// Script one listener: a request whose body carries `tag` gets `reply`.
    /// Unmatched POSTs still land in the transcript (and the count).
    async fn script(&self, listener: &'static str, tag: &'static str, reply: Reply) {
        let server = if listener == "primary" {
            &self.primary
        } else {
            &self.standby
        };
        let order = self.order.clone();
        Mock::given(method("POST"))
            .and(path(CHAT))
            .and(body_string_contains(tag))
            .respond_with(move |_: &Request| {
                order.lock().unwrap().push(format!("{listener}:{tag}"));
                reply.template()
            })
            .mount(server)
            .await;
    }

    fn workspace(&self) -> PathBuf {
        fs::canonicalize(self.root.path().join("workspace")).unwrap()
    }

    async fn chats(server: &MockServer) -> Vec<Request> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.method.as_str() == "POST" && request.url.path() == CHAT)
            .collect()
    }

    fn order(&self) -> Vec<String> {
        self.order.lock().unwrap().clone()
    }
}

struct Acp {
    child: Child,
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    stderr: tokio::task::JoinHandle<String>,
    /// Every stdout line, verbatim.
    raw: Vec<String>,
    /// The parsed JSON of each line (`null` for a non-JSON line).
    seen: Vec<Value>,
    workspace: String,
}

impl Acp {
    async fn spawn(fx: &Fx) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rustain"))
            // Startup provider is the first model of an unordered router map;
            // `--model` pins the (primary provider, primary model) pair.
            .args(["--model", PRIMARY_MODEL, "acp"])
            .env_clear()
            .env("HOME", fx.root.path().join("home"))
            .env("RUSTAIN_CONFIG_DIR", {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = fx.root.path().join("config");
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            })
            .env("RUSTAIN_DATA_DIR", fx.data.path())
            .env("RUSTAIN_LOG", "error")
            .env("TZ", "UTC")
            .env("FO236_KEY_PRIMARY", KEY_PRIMARY)
            .env("FO236_KEY_STANDBY", KEY_STANDBY)
            .current_dir(fx.workspace())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn `rustain acp`");
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stderr_pipe = child.stderr.take().unwrap();
        let stderr = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        let mut acp = Self {
            child,
            stdin,
            lines,
            stderr,
            raw: Vec::new(),
            seen: Vec::new(),
            workspace: fx.workspace().display().to_string(),
        };
        acp.send(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
        acp.wait_for(&[1]).await;
        assert_eq!(acp.response(1)["result"]["protocolVersion"], 1);
        acp
    }

    async fn send(&mut self, id: u64, method: &str, params: Value) {
        let mut line = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "method": method,
                "params": params}))
        .unwrap();
        line.push(b'\n');
        self.stdin.write_all(&line).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let mut line =
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
                .unwrap();
        line.push(b'\n');
        self.stdin.write_all(&line).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    /// Stream position of the first `session/update` of `kind` for `session`
    /// whose text satisfies `pred`.
    fn first_update(
        &self,
        session: &str,
        kind: &str,
        pred: impl Fn(&str) -> bool,
    ) -> Option<usize> {
        self.seen.iter().position(|value| {
            value["method"] == "session/update"
                && value["params"]["sessionId"] == session
                && value["params"]["update"]["sessionUpdate"] == kind
                && pred(
                    value["params"]["update"]["content"]["text"]
                        .as_str()
                        .unwrap_or_default(),
                )
        })
    }

    fn response(&self, id: u64) -> &Value {
        let found: Vec<&Value> = self
            .seen
            .iter()
            .filter(|value| {
                value["id"] == id
                    && value.get("method").is_none()
                    && (value.get("result").is_some() || value.get("error").is_some())
            })
            .collect();
        assert_eq!(
            found.len(),
            1,
            "exactly one response for id {id}: {:?}",
            self.raw
        );
        found[0]
    }

    fn has_response(&self, id: u64) -> bool {
        self.seen.iter().any(|value| {
            value["id"] == id
                && value.get("method").is_none()
                && (value.get("result").is_some() || value.get("error").is_some())
        })
    }

    /// Read protocol output until every id has its response (bounded per line).
    async fn wait_for(&mut self, ids: &[u64]) {
        while !ids.iter().all(|id| self.has_response(*id)) {
            let next = tokio::time::timeout(STEP, self.lines.next_line())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "no ACP response for {ids:?} within {STEP:?}: {:?}",
                        self.raw
                    )
                })
                .expect("read ACP stdout");
            let Some(raw) = next else {
                panic!("ACP stdout closed before responses {ids:?}: {:?}", self.raw);
            };
            self.raw.push(raw.clone());
            // Keep `seen` index-aligned with `raw`.
            self.seen
                .push(serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null));
        }
    }

    async fn new_session(&mut self, id: u64) -> String {
        let cwd = self.workspace.clone();
        self.send(id, "session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await;
        self.wait_for(&[id]).await;
        self.response(id)["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new gave no sessionId: {:?}", self.raw))
            .to_owned()
    }

    async fn prompt(&mut self, id: u64, session: &str, text: &str) {
        self.send(
            id,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )
        .await;
    }

    /// Texts of `session/update` notifications of one kind for one session.
    fn updates(&self, session: &str, kind: &str) -> Vec<String> {
        self.seen
            .iter()
            .filter(|value| {
                value["method"] == "session/update"
                    && value["params"]["sessionId"] == session
                    && value["params"]["update"]["sessionUpdate"] == kind
            })
            .map(|value| {
                value["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    /// Raw stdout lines that belong to one session (notifications by `sessionId`).
    fn lines_of(&self, session: &str) -> Vec<&String> {
        self.raw
            .iter()
            .zip(&self.seen)
            .filter(|(_, value)| value["params"]["sessionId"] == session)
            .map(|(raw, _)| raw)
            .collect()
    }

    /// EOF on stdin ends the server; drain, reap, and return (stdout, stderr).
    async fn finish(mut self) -> (Vec<String>, String) {
        drop(self.stdin);
        while let Some(raw) = tokio::time::timeout(STEP, self.lines.next_line())
            .await
            .expect("ACP stdout did not close after stdin EOF")
            .expect("read ACP stdout")
        {
            self.raw.push(raw);
        }
        tokio::time::timeout(STEP, self.child.wait())
            .await
            .expect("ACP child did not exit after stdin EOF")
            .expect("wait for ACP child");
        (self.raw, self.stderr.await.unwrap())
    }
}

fn assert_no_credentials(stdout: &[String], stderr: &str) {
    for canary in [KEY_PRIMARY, KEY_STANDBY] {
        assert!(
            stdout.iter().all(|line| !line.contains(canary)) && !stderr.contains(canary),
            "credential canary {canary} reached client-visible output"
        );
    }
}

/// Drive one session through one prompt and shut the server down.
async fn one_prompt(fx: &Fx, tag: &str) -> (Acp, String) {
    let mut acp = Acp::spawn(fx).await;
    let session = acp.new_session(2).await;
    acp.prompt(3, &session, tag).await;
    acp.wait_for(&[3]).await;
    (acp, session)
}

/// Verification 1 (ACP): eligible failure of the first provider, standby
/// answers; two concurrent sessions; advisory is a thought chunk, never answer
/// text, and never reaches the other session.
#[tokio::test]
async fn acp_switches_once_on_an_eligible_failure_without_contaminating_the_answer_or_the_other_session()
 {
    let fx = Fx::new(false).await;
    // Session 1: primary is unavailable. Session 2: primary is healthy.
    fx.script(
        "primary",
        TAG_ONE,
        Reply::Status {
            status: 503,
            body: UNAVAILABLE_BODY,
            retry_after: None,
        },
    )
    .await;
    fx.script("primary", TAG_TWO, Reply::Answer(ANSWER_PRIMARY))
        .await;
    fx.script("standby", TAG_ONE, Reply::Answer(ANSWER_STANDBY))
        .await;
    fx.script("standby", TAG_TWO, Reply::Answer(ANSWER_STANDBY))
        .await;

    let mut acp = Acp::spawn(&fx).await;
    let one = acp.new_session(2).await;
    let two = acp.new_session(3).await;
    assert_ne!(one, two);
    // Both prompts are in flight before either response is read.
    acp.prompt(4, &one, TAG_ONE).await;
    acp.prompt(5, &two, TAG_TWO).await;
    acp.wait_for(&[4, 5]).await;

    // One stop reason each, no error.
    for id in [4, 5] {
        let response = acp.response(id);
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    }

    // Session 1: ONE final answer chunk set, from the standby only.
    let answer_one = acp.updates(&one, "agent_message_chunk");
    assert_eq!(answer_one.join(""), ANSWER_STANDBY, "{:?}", acp.raw);
    assert!(
        answer_one.iter().all(|text| !text.contains(ADVISORY)),
        "advisory leaked into answer chunks: {answer_one:?}"
    );
    // The advisory is a non-answer notification, exactly once, naming both ends.
    let advisories = acp.updates(&one, "agent_thought_chunk");
    assert_eq!(advisories.len(), 1, "{advisories:?}");
    assert!(advisories[0].contains(ADVISORY), "{}", advisories[0]);
    assert!(
        advisories[0].contains("primary") && advisories[0].contains("standby"),
        "{}",
        advisories[0]
    );
    for forbidden in [
        UNAVAILABLE_BODY,
        "fo236 unavailable",
        KEY_PRIMARY,
        KEY_STANDBY,
    ] {
        assert!(
            !advisories[0].contains(forbidden),
            "advisory carries provider detail {forbidden}"
        );
    }

    // One stream: the advisory (sent when the replacement is admitted) precedes
    // the first answer chunk of the same session.
    let notice_at = acp
        .first_update(&one, "agent_thought_chunk", |text| text.contains(ADVISORY))
        .unwrap();
    let answer_at = acp
        .first_update(&one, "agent_message_chunk", |_| true)
        .unwrap();
    assert!(
        notice_at < answer_at,
        "{notice_at} !< {answer_at}: {:?}",
        acp.raw
    );

    // Session 2: its own primary answer, and never session 1's advisory.
    assert_eq!(
        acp.updates(&two, "agent_message_chunk").join(""),
        ANSWER_PRIMARY
    );
    assert!(acp.updates(&two, "agent_thought_chunk").is_empty());
    assert!(
        acp.lines_of(&two)
            .iter()
            .all(|line| !line.contains(ADVISORY) && !line.contains(ANSWER_STANDBY)),
        "session 2 saw a failover advisory or the standby answer"
    );
    // No notice travels outside a session-addressed update.
    assert_eq!(
        acp.raw
            .iter()
            .filter(|line| line.contains(ADVISORY))
            .count(),
        1,
        "{:?}",
        acp.raw
    );

    let (stdout, stderr) = acp.finish().await;
    assert_no_credentials(&stdout, &stderr);

    // Request counts at EVERY listener: primary saw both sessions, standby only
    // the failed-over one, each once.
    let primary = Fx::chats(&fx.primary).await;
    let standby = Fx::chats(&fx.standby).await;
    assert_eq!(primary.len(), 2, "{primary:?}");
    assert_eq!(standby.len(), 1, "{standby:?}");
    let body = |request: &Request| serde_json::from_slice::<Value>(&request.body).unwrap();
    let standby_body = body(&standby[0]);
    assert_eq!(standby_body["model"], STANDBY_MODEL, "{standby_body}");
    assert!(standby_body.to_string().contains(TAG_ONE));
    assert!(!standby_body.to_string().contains(TAG_TWO));
    for request in &primary {
        assert_eq!(body(request)["model"], PRIMARY_MODEL);
        assert_eq!(
            request
                .headers
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap(),
            format!("Bearer {KEY_PRIMARY}"),
            "primary received a credential that is not its own"
        );
    }
    assert_eq!(
        standby[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("Bearer {KEY_STANDBY}"),
        "standby received a credential that is not its own"
    );
    // Ordered requests: the primary's failed attempt precedes the standby's.
    let order = fx.order();
    let failed = order
        .iter()
        .position(|entry| *entry == format!("primary:{TAG_ONE}"))
        .unwrap_or_else(|| panic!("{order:?}"));
    let replaced = order
        .iter()
        .position(|entry| *entry == format!("standby:{TAG_ONE}"))
        .unwrap_or_else(|| panic!("{order:?}"));
    assert!(failed < replaced, "{order:?}");
    assert!(
        !order.contains(&format!("standby:{TAG_TWO}")),
        "session 2 reached the standby: {order:?}"
    );
}

struct Run {
    primary: usize,
    standby: usize,
    stdout: Vec<String>,
    response: Value,
    /// Client-concatenated `agent_message_chunk` text.
    answer: String,
    /// Texts of every `agent_thought_chunk`.
    thoughts: Vec<String>,
}

/// Run one prompt with the given listener replies; observe both listeners.
async fn scenario(primary_reply: Reply, standby_reply: Reply, daily_limit: bool) -> Run {
    let fx = Fx::new(daily_limit).await;
    fx.script("primary", TAG_ONE, primary_reply).await;
    // A standby that WOULD answer: only a request count shows it was not asked.
    fx.script("standby", TAG_ONE, standby_reply).await;
    let (acp, session) = one_prompt(&fx, TAG_ONE).await;
    let response = acp.response(3).clone();
    let answer = acp.updates(&session, "agent_message_chunk").join("");
    let thoughts = acp.updates(&session, "agent_thought_chunk");
    let (stdout, stderr) = acp.finish().await;
    assert_no_credentials(&stdout, &stderr);
    Run {
        primary: Fx::chats(&fx.primary).await.len(),
        standby: Fx::chats(&fx.standby).await.len(),
        stdout,
        response,
        answer,
        thoughts,
    }
}

fn status(status: u16, body: &'static str, retry_after: Option<&'static str>) -> Reply {
    Reply::Status {
        status,
        body,
        retry_after,
    }
}

/// Negative controls: a terminal 401 and a hard quota 429 stop the turn with the
/// agent's native terminal outcome (`stopReason: refusal` result, no JSON-RPC
/// error); exactly one primary attempt, zero standby requests, and neither a
/// switch advisory nor the standby's answer reaches the client.
#[tokio::test]
async fn acp_terminal_auth_and_hard_quota_never_reach_the_standby() {
    for (label, reply) in [
        ("401", status(401, AUTH_BODY, None)),
        ("hard quota 429", status(429, QUOTA_BODY, Some("1"))),
    ] {
        let run = scenario(reply, Reply::Answer(ANSWER_STANDBY), false).await;
        assert_eq!(run.primary, 1, "{label}: exactly one primary attempt");
        assert_eq!(run.standby, 0, "{label}: zero standby requests");
        assert!(
            run.response.get("error").is_none(),
            "{label}: {}",
            run.response
        );
        assert_eq!(run.response["result"]["stopReason"], "refusal", "{label}");
        assert!(
            run.stdout
                .iter()
                .all(|line| !line.contains(ADVISORY) && !line.contains(ANSWER_STANDBY)),
            "{label}: {:?}",
            run.stdout
        );
    }
}

/// Positive control for the throttle class: a typed temporary `rate_limit_error`
/// 429 IS eligible, in contrast to the hard quota above.
#[tokio::test]
async fn acp_a_typed_temporary_throttle_switches_to_the_standby() {
    let run = scenario(
        status(429, THROTTLE_BODY, Some("1")),
        Reply::Answer(ANSWER_STANDBY),
        false,
    )
    .await;
    assert_eq!((run.primary, run.standby), (1, 1), "{:?}", run.stdout);
    assert_eq!(run.response["result"]["stopReason"], "end_turn");
    assert_eq!(run.answer, ANSWER_STANDBY);
    assert_eq!(run.thoughts.len(), 1, "{:?}", run.thoughts);
}

/// The ACP surface cannot enforce `[budget].daily_limit_usd` at a replacement
/// admission, so with a daily limit configured the route is pinned: an
/// otherwise eligible 503 reaches no alternative.
#[tokio::test]
async fn acp_with_a_daily_limit_configured_offers_no_alternative() {
    let run = scenario(
        status(503, UNAVAILABLE_BODY, None),
        Reply::Answer(ANSWER_STANDBY),
        true,
    )
    .await;
    assert_eq!(run.primary, 1, "{:?}", run.stdout);
    assert_eq!(run.standby, 0, "zero standby requests under a daily limit");
    assert!(run.response.get("error").is_none(), "{}", run.response);
    assert_eq!(run.response["result"]["stopReason"], "refusal");
    assert!(
        run.stdout
            .iter()
            .all(|line| !line.contains(ADVISORY) && !line.contains(ANSWER_STANDBY)),
        "{:?}",
        run.stdout
    );
}

/// Exhausted chain (both providers 503): each is tried once, no answer text is
/// produced, and the stop notice is NOT an answer chunk (it is a thought chunk,
/// like the switch advisory). The turn does not report `end_turn`.
#[tokio::test]
async fn acp_an_exhausted_chain_reports_its_stop_notice_outside_the_answer() {
    let run = scenario(
        status(503, UNAVAILABLE_BODY, None),
        status(503, UNAVAILABLE_BODY, None),
        false,
    )
    .await;
    assert_eq!((run.primary, run.standby), (1, 1), "{:?}", run.stdout);
    assert_eq!(
        run.answer, "",
        "the client-concatenated answer must be empty: {:?}",
        run.stdout
    );
    assert!(
        run.thoughts
            .iter()
            .any(|text| text.contains("Provider failover stopped")),
        "the stop notice is a thought chunk: {:?}",
        run.stdout
    );
    assert_ne!(
        run.response["result"]["stopReason"], "end_turn",
        "{}",
        run.response
    );
}

/// Cancel between the primary's failure and the standby's admission. Both
/// sessions' primary requests are held at the listener (a 3 s response delay is
/// the window; the cancel is sent as soon as both requests have ARRIVED, which
/// the listeners' own order log proves). Session 1 is cancelled: the standby
/// gets zero requests and no advisory appears; session 2's request completes.
/// NOTE: not a strict barrier — wiremock responders are synchronous, so the
/// window is a delay, not a latch; a stall of > 3 s between arrival and cancel
/// would fail the test (never pass it falsely).
#[tokio::test]
async fn acp_a_cancelled_switching_turn_never_reaches_the_standby_and_spares_the_other_session() {
    let fx = Fx::new(false).await;
    fx.script(
        "primary",
        TAG_ONE,
        Reply::Delayed(Box::new(status(503, UNAVAILABLE_BODY, None)), 3000),
    )
    .await;
    fx.script(
        "primary",
        TAG_TWO,
        Reply::Delayed(Box::new(Reply::Answer(ANSWER_PRIMARY)), 3000),
    )
    .await;
    fx.script("standby", TAG_ONE, Reply::Answer(ANSWER_STANDBY))
        .await;
    fx.script("standby", TAG_TWO, Reply::Answer(ANSWER_STANDBY))
        .await;

    let mut acp = Acp::spawn(&fx).await;
    let one = acp.new_session(2).await;
    let two = acp.new_session(3).await;
    acp.prompt(4, &one, TAG_ONE).await;
    acp.prompt(5, &two, TAG_TWO).await;
    // Bounded wait until both held requests have reached the primary.
    let arrived = [format!("primary:{TAG_ONE}"), format!("primary:{TAG_TWO}")];
    tokio::time::timeout(STEP, async {
        while !arrived.iter().all(|entry| fx.order().contains(entry)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both primary requests arrive");
    acp.notify("session/cancel", json!({"sessionId": one}))
        .await;
    acp.wait_for(&[4, 5]).await;

    assert_eq!(acp.response(4)["result"]["stopReason"], "cancelled");
    assert_eq!(acp.response(5)["result"]["stopReason"], "end_turn");
    assert_eq!(
        acp.updates(&two, "agent_message_chunk").join(""),
        ANSWER_PRIMARY
    );
    assert!(
        acp.raw.iter().all(|line| !line.contains(ADVISORY)),
        "no advisory for a switch that was never admitted: {:?}",
        acp.raw
    );
    let (stdout, stderr) = acp.finish().await;
    assert_no_credentials(&stdout, &stderr);
    assert_eq!(Fx::chats(&fx.primary).await.len(), 2);
    assert_eq!(Fx::chats(&fx.standby).await.len(), 0, "{:?}", fx.order());
}
