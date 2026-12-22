#![cfg(all(
    unix,
    target_os = "linux",
    feature = "tool-output-offload",
    feature = "sandbox",
    feature = "openai"
))]
//! Story 23.3 AC6 (ACP leg) — tool-output offload through the real `rustain acp` stdio front
//! door, against a scripted loopback OpenAI-compatible provider.
//!
//! One session: the model reads a file larger than the offload threshold, the next provider
//! request carries a marked excerpt and a reference (not the body), the model pages the stored
//! output with `ReadToolOutput` and the page equals the stored bytes at that offset. A second
//! `rustain acp` process then loads the session (`session/load`), and a new prompt pages the
//! same reference out of the resumed history. Every observation is a provider request body or
//! a line the child wrote; nothing here touches the store in memory.
//!
//! The store is enabled only behind an enforcing Landlock sandbox: without Landlock the test
//! prints `SKIPPED` and returns (`RUSTAIN_REQUIRE_LANDLOCK=1` turns that into a failure).

use crate::conformance_23_8_acp_trace::data_root_parent;

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const STEP: Duration = Duration::from_secs(60);
const MODEL: &str = "off233-model";
const KEY_ENV: &str = "OFF233_KEY";
const KEY: &str = "off233-canary-credential";
const FIRST: &str = "OFF233-PROMPT-ONE";
const SECOND: &str = "OFF233-PROMPT-TWO";
const HANG: &str = "OFF233-PROMPT-HANG";
const HOLD: &str = "OFF233-PROMPT-HOLD";
const PLAIN: &str = "OFF233-PROMPT-PLAIN";
const DONE_ONE: &str = "OFF233-ANSWER-ONE";
const DONE_TWO: &str = "OFF233-ANSWER-TWO";
const LINES: usize = 1300;
const PAGE_AT: usize = 20_000;
const PAGE_LEN: usize = 64;

fn filler(n: usize) -> String {
    format!("row {n:05} lorem ipsum dolor sit amet consectetur adipiscing elit")
}

/// The file's `Read` rendering: `<n>\t<line>` joined by newlines.
fn rendering() -> String {
    (1..=LINES)
        .map(|n| format!("{n}\t{}", filler(n)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn sse(chunks: &[Value]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str(&format!("data: {chunk}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn text_reply(text: &str) -> String {
    sse(&[
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}),
    ])
}

fn tool_reply(id: &str, name: &str, input: &Value) -> String {
    sse(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,
            "type":"function","function":{"name":name,"arguments":input.to_string()}}]},
            "finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}),
    ])
}

/// The first issued reference in `text`.
fn handle_in(text: &str) -> Option<String> {
    let at = text.find("tout1-")?;
    let tail = text.get(at..at + "tout1-".len() + 32)?;
    Some(tail.to_owned())
}

/// What the scripted model does with one request: read the file for the first prompt, page
/// the stored output after the excerpt arrives, answer after the page.
fn next_step(body: &Value, file: &str) -> String {
    let messages = body["messages"].as_array().expect("messages");
    let last = messages.last().expect("a last message");
    let page = |handle: &str| {
        tool_reply(
            "c-page",
            "ReadToolOutput",
            &json!({"reference": handle, "offset": PAGE_AT, "length": PAGE_LEN}),
        )
    };
    match last["role"].as_str() {
        Some("tool") => match last["tool_call_id"].as_str() {
            Some("c-read") => {
                let content = last["content"].to_string();
                page(&handle_in(&content).expect("the excerpt carries a reference"))
            }
            Some("c-page") => {
                let all = body.to_string();
                text_reply(if all.contains(SECOND) {
                    DONE_TWO
                } else {
                    DONE_ONE
                })
            }
            other => panic!("unexpected tool result {other:?}"),
        },
        _ => {
            let prompt = last.to_string();
            if prompt.contains(FIRST) || prompt.contains(HANG) || prompt.contains(HOLD) {
                tool_reply(
                    "c-read",
                    "Read",
                    &json!({"file_path": file, "limit": 100_000}),
                )
            } else if prompt.contains(SECOND) {
                page(&handle_in(&body.to_string()).expect("history carries the reference"))
            } else {
                text_reply("OFF233-ANSWER-PLAIN")
            }
        }
    }
}

/// A barrier the scripted provider waits on: the follow-up request of a `HOLD` turn announces
/// itself and is answered only after the test releases it.
#[derive(Clone, Default)]
struct Gate {
    arrived: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl Gate {
    fn hold(&self) {
        self.arrived.store(true, Ordering::SeqCst);
        let started = std::time::Instant::now();
        while !self.release.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(90) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    async fn arrived(&self) {
        let end = tokio::time::Instant::now() + STEP;
        while !self.arrived.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < end,
                "the held request never arrived"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn reset(&self) {
        self.arrived.store(false, Ordering::SeqCst);
        self.release.store(false, Ordering::SeqCst);
    }

    fn open(&self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

struct Fx {
    root: tempfile::TempDir,
    data: tempfile::TempDir,
    server: MockServer,
    bodies: Arc<Mutex<Vec<Value>>>,
    gate: Gate,
}

impl Fx {
    async fn new() -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let data = tempfile::tempdir_in(data_root_parent::data_root_parent()).unwrap();
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&server)
            .await;
        let config = format!(
            "model = {MODEL:?}\n[provider.off]\nprovider_id = \"off\"\n\
             kind = \"openai-compatible\"\nmodel_id = {MODEL:?}\napi_key_env = {KEY_ENV:?}\n\
             supports_tools = true\ncontext_window = 200000\ndiscover_models = false\n\
             base_url = {:?}\n",
            format!("{}/v1", server.uri())
        );
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        let fx = Self {
            root,
            data,
            server,
            bodies: Arc::default(),
            gate: Gate::default(),
        };
        fs::write(fx.workspace().join("big.txt"), {
            let lines: Vec<String> = (1..=LINES).map(filler).collect();
            lines.join("\n")
        })
        .unwrap();
        let file = fx.workspace().join("big.txt").display().to_string();
        let bodies = fx.bodies.clone();
        let gate = fx.gate.clone();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).expect("JSON body");
                let reply = next_step(&body, &file);
                // The request that follows the interrupted turn's `Read` result never answers.
                let hangs = body.to_string().contains(HANG)
                    && body["messages"]
                        .as_array()
                        .and_then(|m| m.last())
                        .is_some_and(|m| m["role"] == "tool");
                // The request carrying a `HOLD` turn's published excerpt waits for the test.
                if body.to_string().contains(HOLD)
                    && body["messages"]
                        .as_array()
                        .and_then(|m| m.last())
                        .is_some_and(|m| m["role"] == "tool" && m["tool_call_id"] == "c-read")
                {
                    gate.hold();
                }
                bodies.lock().unwrap().push(body);
                let template = ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream");
                if hangs {
                    template.set_delay(Duration::from_secs(300))
                } else {
                    template
                }
            })
            .mount(&fx.server)
            .await;
        fx
    }

    fn workspace(&self) -> PathBuf {
        fs::canonicalize(self.root.path().join("workspace")).unwrap()
    }

    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }

    fn objects(&self, ext: &str) -> usize {
        fn walk(dir: &std::path::Path, ext: &str, count: &mut usize) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, ext, count);
                } else if path
                    .parent()
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == "tool-output")
                    && path.extension().is_some_and(|e| e == ext)
                {
                    *count += 1;
                }
            }
        }
        let mut count = 0;
        walk(&self.data.path().join("session-stores"), ext, &mut count);
        count
    }
}

struct Acp {
    child: Child,
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    stderr: tokio::task::JoinHandle<String>,
    raw: Vec<String>,
    seen: Vec<Value>,
    workspace: String,
}

impl Acp {
    async fn spawn(fx: &Fx) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rustain"))
            .args(["--model", MODEL, "acp"])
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
            .env(KEY_ENV, KEY)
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
        acp
    }

    async fn send(&mut self, id: u64, method: &str, params: Value) {
        let mut line = serde_json::to_vec(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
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

    fn has_response(&self, id: u64) -> bool {
        self.seen.iter().any(|value| {
            value["id"] == id
                && value.get("method").is_none()
                && (value.get("result").is_some() || value.get("error").is_some())
        })
    }

    fn response(&self, id: u64) -> &Value {
        self.seen
            .iter()
            .find(|value| {
                value["id"] == id
                    && value.get("method").is_none()
                    && (value.get("result").is_some() || value.get("error").is_some())
            })
            .unwrap_or_else(|| panic!("no response for {id}: {:?}", self.raw))
    }

    async fn wait_for(&mut self, ids: &[u64]) {
        while !ids.iter().all(|id| self.has_response(*id)) {
            let next = tokio::time::timeout(STEP, self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("no ACP response for {ids:?}: {:?}", self.raw))
                .expect("read ACP stdout");
            let Some(raw) = next else {
                panic!("ACP stdout closed before responses {ids:?}: {:?}", self.raw);
            };
            self.raw.push(raw.clone());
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
            .unwrap_or_else(|| panic!("no sessionId: {:?}", self.raw))
            .to_owned()
    }

    async fn load_session(&mut self, id: u64, session: &str) {
        let cwd = self.workspace.clone();
        self.send(
            id,
            "session/load",
            json!({"sessionId": session, "cwd": cwd, "mcpServers": []}),
        )
        .await;
        self.wait_for(&[id]).await;
        assert!(
            self.response(id).get("error").is_none(),
            "session/load failed: {:?}",
            self.raw
        );
    }

    async fn prompt(&mut self, id: u64, session: &str, text: &str) {
        self.send(
            id,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )
        .await;
        self.wait_for(&[id]).await;
        assert_eq!(
            self.response(id)["result"]["stopReason"],
            "end_turn",
            "{:?}",
            self.raw
        );
    }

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
            .expect("ACP child did not exit")
            .expect("wait for ACP child");
        (self.raw, self.stderr.await.unwrap())
    }
}

fn tool_message<'a>(body: &'a Value, call: &str) -> &'a str {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == call)
        .and_then(|m| m["content"].as_str())
        .unwrap_or_else(|| panic!("no tool message {call}"))
}

/// An oversized `Read` over ACP: the model gets an excerpt and a reference, pages the stored
/// bytes, and a second process that loads the session pages the same reference again.
#[tokio::test]
async fn acp_offloads_an_oversized_result_pages_it_and_pages_it_again_after_session_load() {
    const NAME: &str =
        "acp_offloads_an_oversized_result_pages_it_and_pages_it_again_after_session_load";
    if !require_landlock(NAME, MIN_ABI) {
        eprintln!("SKIPPED {NAME}: Landlock ABI {MIN_ABI} is unavailable");
        return;
    }
    let fx = Fx::new().await;
    let whole = rendering();
    assert!(whole.len() > 64 * 1024);

    let mut acp = Acp::spawn(&fx).await;
    let session = acp.new_session(2).await;
    acp.prompt(3, &session, FIRST).await;
    let bodies = fx.bodies();
    assert_eq!(bodies.len(), 3, "{:?}", acp.raw);
    // The tool is advertised, the excerpt is marked and bounded, and the body is not inline.
    assert!(
        bodies[0]["tools"].to_string().contains("ReadToolOutput"),
        "the reader is advertised"
    );
    let excerpt = tool_message(&bodies[1], "c-read");
    assert!(excerpt.starts_with("[output truncated"), "{excerpt}");
    let handle = handle_in(excerpt).expect("a reference was issued");
    assert!(excerpt.len() < 4096 && !excerpt.contains(&filler(LINES)));
    // The page is exactly the stored bytes at that offset.
    let page = tool_message(&bodies[2], "c-page");
    assert!(
        page.contains(&format!(
            "bytes {PAGE_AT}..{} of {}",
            PAGE_AT + PAGE_LEN,
            whole.len()
        )),
        "{page}"
    );
    assert!(
        page.ends_with(&whole[PAGE_AT..PAGE_AT + PAGE_LEN]),
        "{page}"
    );
    assert_eq!(fx.objects("body"), 1);
    assert_eq!(fx.objects("receipt"), 1);
    let (stdout, stderr) = acp.finish().await;
    for line in stdout.iter().chain(std::iter::once(&stderr)) {
        assert!(!line.contains(KEY), "credential in client-visible output");
    }

    // A fresh process loads the session; the reference still reads the same bytes.
    let mut acp = Acp::spawn(&fx).await;
    acp.load_session(2, &session).await;
    acp.prompt(3, &session, SECOND).await;
    let bodies = fx.bodies();
    assert_eq!(bodies.len(), 5, "{:?}", acp.raw);
    let page = tool_message(&bodies[4], "c-page");
    assert!(page.contains(&handle), "{page}");
    assert!(
        page.ends_with(&whole[PAGE_AT..PAGE_AT + PAGE_LEN]),
        "{page}"
    );
    assert_eq!(fx.objects("body"), 1, "the object survived the restart");
    let _ = acp.finish().await;
}

/// Every distinct reference the saved session files (everything but the private object
/// directories) carry.
fn history_handles(data: &std::path::Path) -> std::collections::BTreeSet<String> {
    fn walk(dir: &std::path::Path, out: &mut std::collections::BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_none_or(|n| n != "tool-output") {
                    walk(&path, out);
                }
            } else if let Ok(bytes) = fs::read(&path) {
                let text = String::from_utf8_lossy(&bytes);
                let mut rest = text.as_ref();
                while let Some(at) = rest.find("tout1-") {
                    if let Some(handle) = handle_in(&rest[at..]) {
                        out.insert(handle);
                    }
                    rest = &rest[at + "tout1-".len()..];
                }
            }
        }
    }
    let mut out = std::collections::BTreeSet::new();
    walk(&data.join("session-stores"), &mut out);
    out
}

/// A process killed while its turn is held open after the oversized `Read` result was
/// published: after a new process loads the session and runs the next turn, the store holds
/// exactly the references the saved history carries.
#[tokio::test]
async fn acp_an_interrupted_turn_leaves_no_object_the_history_does_not_carry_after_the_next_turn() {
    const NAME: &str =
        "acp_an_interrupted_turn_leaves_no_object_the_history_does_not_carry_after_the_next_turn";
    if !require_landlock(NAME, MIN_ABI) {
        eprintln!("SKIPPED {NAME}: Landlock ABI {MIN_ABI} is unavailable");
        return;
    }
    let fx = Fx::new().await;
    let mut acp = Acp::spawn(&fx).await;
    let session = acp.new_session(2).await;
    acp.send(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": HANG}]}),
    )
    .await;
    // The second request (carrying the published excerpt) is held open by the provider.
    let end = tokio::time::Instant::now() + STEP;
    while fx.bodies().len() < 2 {
        assert!(
            tokio::time::Instant::now() < end,
            "the provider never saw the follow-up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fx.objects("body"), 1, "the published object exists");
    // The client process dies with the turn held open.
    acp.child.kill().await.expect("kill the ACP child");
    drop(acp);

    let mut acp = Acp::spawn(&fx).await;
    acp.load_session(2, &session).await;
    acp.prompt(3, &session, PLAIN).await;
    let handles = history_handles(fx.data.path());
    assert_eq!(fx.objects("body"), handles.len(), "objects {handles:?}");
    assert_eq!(fx.objects("receipt"), handles.len(), "receipts {handles:?}");
    let _ = acp.finish().await;
}

/// Remove every write permission from the session store's non-object directories: the next
/// save of the session is deterministically refused while the private object directories (and
/// so a sweep) stay writable.
fn refuse_session_writes(data: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    fn walk(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        out.push(dir.to_path_buf());
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.file_name().is_none_or(|n| n != "tool-output") {
                walk(&path, out);
            }
        }
    }
    let mut dirs = Vec::new();
    walk(&data.join("session-stores"), &mut dirs);
    for dir in dirs {
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o500));
    }
}

fn allow_session_writes(data: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    fn walk(dir: &std::path::Path) {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                walk(&entry.path());
            }
        }
    }
    walk(&data.join("session-stores"));
}

/// [AC4, ACP] A prompt that issued a reference answers only after its tool output is settled:
/// at the end of a normal turn every pair matches accepted history; under a live
/// `session/cancel` and under a refused final save the turn's unadopted pair is gone before
/// the answer, with no second prompt and no restart, and the earlier saved pair stays readable.
#[tokio::test]
async fn acp_settles_offloads_at_turn_end() {
    const NAME: &str = "acp_settles_offloads_at_turn_end";
    if !require_landlock(NAME, MIN_ABI) {
        eprintln!("SKIPPED {NAME}: Landlock ABI {MIN_ABI} is unavailable");
        return;
    }
    let fx = Fx::new().await;
    let whole = rendering();
    let mut acp = Acp::spawn(&fx).await;
    let session = acp.new_session(2).await;
    // The earlier accepted pair.
    acp.prompt(3, &session, FIRST).await;
    assert_eq!(fx.objects("receipt"), 1);

    // Normal end of a turn that issued a second reference: both pairs are accepted.
    fx.gate.reset();
    acp.send(
        4,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": HOLD}]}),
    )
    .await;
    fx.gate.arrived().await;
    assert_eq!(fx.objects("receipt"), 2, "issued, not yet adopted");
    fx.gate.open();
    acp.wait_for(&[4]).await;
    assert_eq!(
        acp.response(4)["result"]["stopReason"],
        "end_turn",
        "{:?}",
        acp.raw
    );
    let handles = history_handles(fx.data.path());
    assert_eq!(handles.len(), 2, "{handles:?}");
    assert_eq!(
        fx.objects("receipt"),
        handles.len(),
        "pairs match accepted history at the answer"
    );
    assert_eq!(fx.objects("body"), handles.len());

    // Live cancel: the answer arrives after the interrupted turn is settled.
    fx.gate.reset();
    acp.send(
        5,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": HOLD}]}),
    )
    .await;
    fx.gate.arrived().await;
    assert_eq!(
        fx.objects("receipt"),
        3,
        "the interrupted turn really issued a pair"
    );
    acp.notify("session/cancel", json!({"sessionId": session}))
        .await;
    fx.gate.open();
    acp.wait_for(&[5]).await;
    assert_eq!(
        acp.response(5)["result"]["stopReason"],
        "cancelled",
        "{:?}",
        acp.raw
    );
    let handles = history_handles(fx.data.path());
    assert_eq!(
        fx.objects("receipt"),
        handles.len(),
        "pairs match accepted history after a cancel: {handles:?}"
    );
    assert!(
        handles.len() >= 2,
        "the earlier accepted pairs survive: {handles:?}"
    );
    let kept = handles.len();
    let _ = acp.finish().await;

    // Refused final save (a fresh process; the session was cancelled in the old one).
    let mut acp = Acp::spawn(&fx).await;
    acp.load_session(2, &session).await;
    fx.gate.reset();
    acp.send(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": HOLD}]}),
    )
    .await;
    fx.gate.arrived().await;
    assert_eq!(fx.objects("receipt"), kept + 1);
    refuse_session_writes(fx.data.path());
    fx.gate.open();
    acp.wait_for(&[3]).await;
    allow_session_writes(fx.data.path());
    let handles = history_handles(fx.data.path());
    assert_eq!(
        handles.len(),
        kept,
        "the refused turn adopted nothing: {handles:?}"
    );
    assert_eq!(
        fx.objects("receipt"),
        kept,
        "its unadopted pair is gone at the answer"
    );
    // The adopted positive control is still readable afterwards.
    acp.prompt(4, &session, SECOND).await;
    let bodies = fx.bodies();
    let page = tool_message(bodies.last().unwrap(), "c-page");
    assert!(
        page.ends_with(&whole[PAGE_AT..PAGE_AT + PAGE_LEN]),
        "{page}"
    );
    let _ = acp.finish().await;
}
