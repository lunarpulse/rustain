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

#[path = "../common/data_root_parent.rs"]
mod data_root_parent;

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
            .env("RUSTAIN_CONFIG_DIR", fx.root.path().join("config"))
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

/// Run one prompt whose primary reply is `reply`; returns
/// `(primary POSTs, standby POSTs, all stdout, the prompt's response)`.
async fn scenario(reply: Reply, daily_limit: bool) -> (usize, usize, Vec<String>, Value) {
    let fx = Fx::new(daily_limit).await;
    fx.script("primary", TAG_ONE, reply).await;
    // The standby WOULD answer: only a request count can show it was not asked.
    fx.script("standby", TAG_ONE, Reply::Answer(ANSWER_STANDBY))
        .await;
    let (acp, _session) = one_prompt(&fx, TAG_ONE).await;
    let response = acp.response(3).clone();
    let (stdout, stderr) = acp.finish().await;
    assert_no_credentials(&stdout, &stderr);
    (
        Fx::chats(&fx.primary).await.len(),
        Fx::chats(&fx.standby).await.len(),
        stdout,
        response,
    )
}

/// Negative controls: a terminal 401 and a hard quota 429 stop the turn; the
/// standby is never asked and no advisory or standby answer reaches the client.
#[tokio::test]
async fn acp_terminal_auth_and_hard_quota_never_reach_the_standby() {
    for (label, reply) in [
        (
            "401",
            Reply::Status {
                status: 401,
                body: AUTH_BODY,
                retry_after: None,
            },
        ),
        (
            "hard quota 429",
            Reply::Status {
                status: 429,
                body: QUOTA_BODY,
                retry_after: Some("1"),
            },
        ),
    ] {
        let (primary, standby, stdout, response) = scenario(reply, false).await;
        assert_eq!(primary, 1, "{label}: one primary attempt");
        assert_eq!(standby, 0, "{label}: zero standby requests");
        assert!(
            response.get("result").is_some() || response.get("error").is_some(),
            "{label}: {response}"
        );
        assert!(
            stdout
                .iter()
                .all(|line| !line.contains(ADVISORY) && !line.contains(ANSWER_STANDBY)),
            "{label}: {stdout:?}"
        );
    }
}

/// Positive control for the throttle class: a typed temporary `rate_limit_error`
/// 429 IS eligible, in contrast to the hard quota above.
#[tokio::test]
async fn acp_a_typed_temporary_throttle_switches_to_the_standby() {
    let (primary, standby, stdout, response) = scenario(
        Reply::Status {
            status: 429,
            body: THROTTLE_BODY,
            retry_after: Some("1"),
        },
        false,
    )
    .await;
    assert_eq!((primary, standby), (1, 1), "{stdout:?}");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(stdout.iter().any(|line| line.contains(ANSWER_STANDBY)));
}

/// The ACP surface cannot enforce `[budget].daily_limit_usd` at a replacement
/// admission, so with a daily limit configured the route is pinned: an
/// otherwise eligible 503 reaches no alternative.
#[tokio::test]
async fn acp_with_a_daily_limit_configured_offers_no_alternative() {
    let (primary, standby, stdout, response) = scenario(
        Reply::Status {
            status: 503,
            body: UNAVAILABLE_BODY,
            retry_after: None,
        },
        true,
    )
    .await;
    assert_eq!(primary, 1, "{stdout:?}");
    assert_eq!(standby, 0, "zero standby requests under a daily limit");
    assert!(
        response.get("result").is_some() || response.get("error").is_some(),
        "{response}"
    );
    assert!(
        stdout
            .iter()
            .all(|line| !line.contains(ADVISORY) && !line.contains(ANSWER_STANDBY)),
        "{stdout:?}"
    );
}
