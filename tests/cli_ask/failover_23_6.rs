#![cfg(all(unix, feature = "anthropic"))]
//! Story 23.6 — provider failover through the real `rustain ask` front door.
//!
//! Every witness drives the pinned `rustain` binary as a subprocess with a cleared
//! environment and private per-test profile/config/data roots. Providers are scripted
//! loopback listeners (plain `127.0.0.1` sockets, Anthropic Messages wire) that record
//! every request they receive; the credentials are distinct non-secret canary strings,
//! and the recorder keeps only *which* canary a request carried, never the header text.
//!
//! Covered here (Verification 1 for `ask`, and items 2, 4, 5 as far as a front door can
//! observe them):
//! * positive control — an eligible A failure (500/502/503/504, typed temporary 429,
//!   connection never established) is followed by exactly one request at B carrying only
//!   B's key, one sanitized stderr notice, one answer, exit 0;
//! * negative controls — hard quota, opaque 429, 401/403/400, non-switch 5xx (529),
//!   content refusal, ambiguous drop after send, first-token disconnect, and a counted
//!   tool effect followed by a failed continuation all leave B with zero requests;
//! * feature disabled / unrelated route; two models on one server; ordered A,B,C chain;
//!   exhaustion; a switch is not inherited by the next turn;
//! * ledger and 23.8 export for A-failure/B-success with capture on and off, and a money
//!   limit failing closed before B;
//! * security — distinct credentials (keystone) with strict listeners, the wrong-header
//!   failure mode, missing B credential, credential-bearing base URL, same-id workspace
//!   substitution, ignored workspace `[failover]`, cross-origin redirects.
//!
//! Not coverable at this door (see the hand-off note): the local TUI, ACP and daemon
//! surfaces, child role routing, cancellation just before B (needs a deterministic
//! barrier inside the turn), and a *successful* money-capped switch (nonbillable proof
//! is not implemented, so a capped switch is a fail-closed stop).

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::conformance_23_8_trace_export::data_root_parent;

// ───────────────────────── canaries ─────────────────────────

const KEY_A: &str = "CANARY-KEY-ALPHA-7c41";
const KEY_B: &str = "CANARY-KEY-BRAVO-2d90";
const KEY_C: &str = "CANARY-KEY-CHARLIE-9a17";
const KEY_EVIL: &str = "CANARY-KEY-EVIL-51be";
const PROMPT: &str = "FAILOVER-PROMPT-CANARY-3391";
const URL_CRED: &str = "URLCRED-CANARY-5520";
const BODY_A: &str = "UPSTREAM-BODY-CANARY-A-0042";
const ANSWER_A: &str = "ANSWER-FROM-ALPHA-4471";
const ANSWER_B: &str = "ANSWER-FROM-BRAVO-8810";
const ANSWER_C: &str = "ANSWER-FROM-CHARLIE-6603";
const ENV_A: &str = "FOVR_KEY_ALPHA";
const ENV_B: &str = "FOVR_KEY_BRAVO";
const ENV_C: &str = "FOVR_KEY_CHARLIE";
const ENV_EVIL: &str = "FOVR_KEY_EVIL";
const M_A: &str = "claude-haiku-4-5";
const M_B: &str = "claude-sonnet-4-6";
const M_C: &str = "claude-opus-4-6";
const EFFECT_FILE: &str = "failover-effect-counter.log";

/// An opaque provider-native handle: A's failed replies carry it in a header, the
/// message id and the body; no later request or output may repeat it.
const HANDLE: &str = "NATIVE-HANDLE-SENTINEL-0d6e";
const SECRETS: [&str; 6] = [KEY_A, KEY_B, KEY_C, KEY_EVIL, URL_CRED, HANDLE];

/// Process-wide arrival order of every recorded request, across all listeners.
static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
const KEY_LABELS: [(&str, &str); 4] =
    [("A", KEY_A), ("B", KEY_B), ("C", KEY_C), ("EVIL", KEY_EVIL)];
const AUTH_A: &str = "x-api-key:A";
const AUTH_B: &str = "x-api-key:B";
const AUTH_C: &str = "x-api-key:C";

// ───────────────────────── scripted listener ─────────────────────────

#[derive(Clone, Debug)]
enum Step {
    /// A complete non-streaming reply.
    Status {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    /// 200 with a complete SSE body.
    Sse(String),
    /// 200 with a partial SSE body, then the socket closes with no terminal event.
    SseThenClose(String),
    /// The request is read in full and the socket closes without a status line.
    CloseAfterRequest,
}

impl Step {
    fn status(status: u16, body: &str) -> Self {
        Self::Status {
            status,
            headers: Vec::new(),
            body: body.to_owned(),
        }
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        if let Self::Status { headers, .. } = &mut self {
            headers.push((name.to_owned(), value.to_owned()));
        }
        self
    }
}

/// One request as the listener saw it. The credential header is reduced to a label.
#[derive(Clone, Debug)]
struct Seen {
    /// Global arrival number: orders requests across listeners.
    seq: u64,
    method: String,
    path: String,
    /// `x-api-key:<A|B|C|EVIL|other>`, `authorization:<label>`, or `none`.
    auth: String,
    /// A canary credential appeared in a header other than the two credential headers.
    stray_canary: bool,
    /// A canary credential appeared in the request body.
    body_canary: bool,
    body: String,
}

impl Seen {
    fn is_message(&self) -> bool {
        self.method == "POST" && self.path.starts_with("/v1/messages")
    }

    fn model(&self) -> String {
        serde_json::from_str::<Value>(&self.body)
            .ok()
            .and_then(|body| body["model"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

struct Server {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    script: Arc<Mutex<VecDeque<Step>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Server {
    /// A listener that answers `script` in order to message POSTs.
    fn start(script: Vec<Step>) -> Self {
        Self::with_requirement(script, None)
    }

    /// A listener that answers 401 (without consuming the script) to any message
    /// request that does not carry exactly the `required` credential label.
    fn strict(required: &str, script: Vec<Step>) -> Self {
        Self::with_requirement(script, Some(required.to_owned()))
    }

    /// A listener that records and never answers a scripted step (every message
    /// POST gets a 400): the adversarial destination.
    fn adversary() -> Self {
        Self::start(Vec::new())
    }

    fn with_requirement(script: Vec<Step>, required: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (seen, script, stop) = (seen.clone(), script.clone(), stop.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let (seen, script, required) = (seen.clone(), script.clone(), required.clone());
                    thread::spawn(move || serve(stream, &script, &seen, required.as_deref()));
                }
            })
        };
        Self {
            addr,
            seen,
            script,
            stop,
            thread: Some(thread),
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Message POSTs: the billable admissions.
    fn posts(&self) -> Vec<Seen> {
        self.seen().into_iter().filter(Seen::is_message).collect()
    }

    /// Every request of any kind.
    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn unconsumed(&self) -> usize {
        self.script.lock().unwrap().len()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A base URL nothing listens on, and that nothing else in this process can come to listen
/// on: the port is bound but never put into the listening state, and the socket is kept
/// for the life of the test process. A connection attempt is refused, as at any closed
/// port. (Releasing the port instead lets a concurrent test's server bind it, and then this
/// test's request lands on that server: the other test sees an extra request, this one
/// sees a refusal that is not a connection failure.)
fn dead_base() -> String {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: plain socket(2) and bind(2) calls on a descriptor this function owns; the
    // address is a fully initialised `sockaddr_in`.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        let socket = OwnedFd::from_raw_fd(fd);
        let mut address: libc::sockaddr_in = std::mem::zeroed();
        address.sin_family = libc::AF_INET as libc::sa_family_t;
        address.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
        let mut length = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let bound = libc::bind(
            fd,
            std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
            length,
        );
        assert_eq!(bound, 0, "bind: {}", std::io::Error::last_os_error());
        let named = libc::getsockname(
            fd,
            std::ptr::addr_of_mut!(address).cast::<libc::sockaddr>(),
            &mut length,
        );
        assert_eq!(named, 0, "getsockname: {}", std::io::Error::last_os_error());
        std::mem::forget(socket);
        format!("http://127.0.0.1:{}", u16::from_be(address.sin_port))
    }
}

fn label_of(value: &str) -> &'static str {
    KEY_LABELS
        .iter()
        .find(|(_, key)| *key == value)
        .map_or("other", |(label, _)| label)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn serve(
    mut stream: TcpStream,
    script: &Mutex<VecDeque<Step>>,
    seen: &Mutex<Vec<Seen>>,
    required: Option<&str>,
) {
    // A bounded read: an idle pre-connection never hangs a handler thread.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = find(&buf, b"\r\n\r\n") {
            break at + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let (mut content_length, mut auth, mut stray) = (0usize, "none".to_owned(), false);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
        match name.as_str() {
            "content-length" => content_length = value.parse().unwrap_or(0),
            "x-api-key" => auth = format!("x-api-key:{}", label_of(value)),
            "authorization" => {
                auth = format!(
                    "authorization:{}",
                    label_of(value.strip_prefix("Bearer ").unwrap_or(value))
                );
            }
            _ => stray |= SECRETS.iter().any(|secret| value.contains(secret)),
        }
    }
    while buf.len() < head_end + content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();
    let record = Seen {
        seq: SEQ.fetch_add(1, Ordering::SeqCst),
        body_canary: SECRETS.iter().any(|secret| body.contains(secret)),
        method,
        path,
        auth,
        stray_canary: stray,
        body,
    };
    let is_message = record.is_message();
    let denied = required.is_some_and(|required| record.auth != required);
    seen.lock().unwrap().push(record);

    let step = if !is_message {
        Step::status(404, "{}")
    } else if denied {
        Step::status(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"rejected"}}"#,
        )
    } else {
        script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Step::status(400, r#"{"error":"unscripted request"}"#))
    };
    let _ = match step {
        Step::Status {
            status,
            headers,
            body,
        } => {
            let extra: String = headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect();
            write!(
                stream,
                "HTTP/1.1 {status} Scripted\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n{extra}\r\n{body}",
                body.len()
            )
        }
        Step::Sse(body) => write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}"
        ),
        Step::SseThenClose(body) => write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}"
        ),
        Step::CloseAfterRequest => Ok(()),
    };
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

// ───────────────────────── Anthropic wire bodies ─────────────────────────

fn sse(events: &[(&str, Value)]) -> String {
    events
        .iter()
        .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
        .collect()
}

fn message_start(input_tokens: u32) -> (&'static str, Value) {
    (
        "message_start",
        json!({"type": "message_start", "message": {"usage": {"input_tokens": input_tokens}}}),
    )
}

fn sse_text(text: &str, input_tokens: u32, output_tokens: u32, stop: &str) -> String {
    sse(&[
        message_start(input_tokens),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": text}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": stop},
                   "usage": {"output_tokens": output_tokens}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ])
}

fn answer(text: &str) -> Step {
    Step::Sse(sse_text(text, 15, 7, "end_turn"))
}

/// A tool call `name(arguments)` streamed in one block; `lead` events precede it.
fn sse_tool(
    name: &str,
    arguments: &Value,
    lead: Vec<(&'static str, Value)>,
    input_tokens: u32,
    output_tokens: u32,
) -> String {
    let arguments = arguments.to_string();
    let mut events = vec![message_start(input_tokens)];
    events.extend(lead);
    events.extend([
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "tool_use", "id": "toolu_failover",
                                     "name": name, "input": {}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1,
                   "delta": {"type": "input_json_delta", "partial_json": arguments}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 1}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                   "usage": {"output_tokens": output_tokens}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]);
    sse(&events)
}

/// The non-idempotent counted effect: every execution appends one line.
fn append_effect() -> Value {
    json!({"command": format!("echo ran >> {EFFECT_FILE}")})
}

/// A transient 503 whose body carries a canary no surface may repeat.
fn unavailable() -> Step {
    Step::status(
        503,
        &format!(
            r#"{{"type":"error","error":{{"type":"api_error","message":"{BODY_A} {HANDLE}"}}}}"#
        ),
    )
    .header("request-id", HANDLE)
    .header("x-session-handle", HANDLE)
}

fn temporary_throttle() -> Step {
    Step::status(
        429,
        &format!(
            r#"{{"type":"error","error":{{"type":"rate_limit_error","message":"{BODY_A}"}}}}"#
        ),
    )
    .header("retry-after", "1")
}

// ───────────────────────── config fixtures ─────────────────────────

fn entry(id: &str, model: &str, base: &str, env: &str) -> String {
    format!(
        "[provider.{id}]\nprovider_id = {id:?}\nkind = \"anthropic\"\nmodel_id = {model:?}\n\
         api_key_env = {env:?}\nauth_header = \"x-api-key\"\ndiscover_models = false\n\
         base_url = {base:?}\n"
    )
}

fn route(primary: (&str, &str), alternatives: &[(&str, &str)]) -> String {
    let alternatives: Vec<String> = alternatives
        .iter()
        .map(|(provider, model)| format!("{{ provider = {provider:?}, model = {model:?} }}"))
        .collect();
    format!(
        "[[failover.routes]]\nprovider = {:?}\nmodel = {:?}\nalternatives = [{}]\n",
        primary.0,
        primary.1,
        alternatives.join(", ")
    )
}

fn config(model: &str, parts: &[String]) -> String {
    format!("model = {model:?}\n\n{}", parts.join("\n"))
}

fn alpha_bravo(a_base: &str, b_base: &str) -> Vec<String> {
    vec![
        entry("alpha", M_A, a_base, ENV_A),
        entry("bravo", M_B, b_base, ENV_B),
    ]
}

fn route_ab() -> String {
    route(("alpha", M_A), &[("bravo", M_B)])
}

fn pricing() -> String {
    format!(
        "[pricing.{M_A}]\ninput_per_million = 1.0\noutput_per_million = 2.0\n\n\
         [pricing.{M_B}]\ninput_per_million = 30.0\noutput_per_million = 60.0\n\n\
         [pricing.{M_C}]\ninput_per_million = 500.0\noutput_per_million = 900.0\n"
    )
}

// ───────────────────────── the real CLI ─────────────────────────

struct World {
    root: tempfile::TempDir,
    /// Owner-private parent of the data root and of the export target directory.
    private: tempfile::TempDir,
    data: PathBuf,
    envs: Vec<(String, String)>,
}

struct Ran {
    output: Output,
}

impl Ran {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn all(&self) -> String {
        format!("{}\n{}", self.stdout(), self.stderr())
    }

    fn doc(&self) -> Value {
        serde_json::from_slice(&self.output.stdout)
            .unwrap_or_else(|e| panic!("ask JSON on stdout ({e}): {}", self.all()))
    }

    fn lines_starting(&self, prefix: &str) -> Vec<String> {
        self.stderr()
            .lines()
            .filter(|line| line.contains(prefix))
            .map(str::to_owned)
            .collect()
    }

    fn assert_exit(&self, code: i32) {
        assert_eq!(self.code(), Some(code), "{}", self.all());
    }

    fn assert_failed(&self) {
        assert!(
            self.code().is_some_and(|code| code != 0),
            "expected a nonzero exit: {}",
            self.all()
        );
    }
}

impl World {
    fn new() -> Self {
        // Data and export output live in an owner-private directory under a trusted
        // parent; workspace fixtures stay outside it (session-storage disjointness).
        let private = tempfile::tempdir_in(data_root_parent::data_root_parent()).unwrap();
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let base = fs::canonicalize(private.path()).unwrap();
        fs::create_dir(base.join("out")).unwrap();
        fs::set_permissions(base.join("out"), fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            data: base.join("data"),
            root,
            private,
            envs: [(ENV_A, KEY_A), (ENV_B, KEY_B), (ENV_C, KEY_C)]
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        }
    }

    fn with_config(config: String) -> Self {
        let world = Self::new();
        world.write_config(&config);
        world
    }

    fn write_config(&self, toml: &str) {
        fs::write(self.root.path().join("config/config.toml"), toml).unwrap();
    }

    fn write_workspace_config(&self, toml: &str) {
        let dir = self.root.path().join("workspace/.rustain");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), toml).unwrap();
    }

    fn without_env(&mut self, name: &str) {
        self.envs.retain(|(key, _)| key != name);
    }

    fn set_env(&mut self, name: &str, value: &str) {
        self.without_env(name);
        self.envs.push((name.to_owned(), value.to_owned()));
    }

    fn workspace(&self) -> PathBuf {
        self.root.path().join("workspace")
    }

    fn command(&self) -> tokio::process::Command {
        let root = self.root.path();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"));
        command
            .env_clear()
            .env("HOME", root.join("home"))
            .env("RUSTAIN_CONFIG_DIR", {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = {
                    // An explicitly named config directory must already exist.
                    let dir = root.join("config");
                    std::fs::create_dir_all(&dir).unwrap();
                    dir
                };
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            })
            .env("RUSTAIN_DATA_DIR", &self.data)
            .env("RUSTAIN_MODELS_DEV_URL", "http://127.0.0.1:1")
            .env("TZ", "UTC")
            .envs(self.envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .current_dir(self.workspace())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn run(mut command: tokio::process::Command) -> Ran {
        let output = tokio::time::timeout(Duration::from_secs(90), command.output())
            .await
            .expect("the CLI did not exit within its bound")
            .expect("launch the CLI");
        Ran { output }
    }

    /// `rustain [global] ask PROMPT [flags] --output-format json`.
    async fn ask(&self, global: &[&str], flags: &[&str]) -> Ran {
        let prompt = format!("say {PROMPT}");
        let mut command = self.command();
        command
            .args(global)
            .args(["ask", prompt.as_str()])
            .args(flags)
            .args(["--output-format", "json"]);
        Self::run(command).await
    }

    fn ledger(&self, session: &str) -> Vec<Value> {
        let path = self.data.join("usage").join(format!("{session}.jsonl"));
        fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("ledger {path:?}: {e}"))
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn spans(&self, session: &str) -> Vec<Value> {
        let path = self.data.join("traces").join(format!("{session}.jsonl"));
        fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("trace {path:?}: {e}"))
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn export(&self, session: &str) -> (Value, String) {
        let target = fs::canonicalize(self.private.path())
            .unwrap()
            .join("out")
            .join(format!("{session}.json"));
        let mut command = self.command();
        command
            .args(["export", "--session-id", session, "--file"])
            .arg(&target);
        let ran = Self::run(command).await;
        ran.assert_exit(0);
        let raw = fs::read_to_string(&target).unwrap();
        (serde_json::from_str(&raw).unwrap(), raw)
    }

    /// Usage, trace and export sinks never carry credentials, the prompt, a provider
    /// body or an endpoint.
    fn assert_sinks_clean(&self, extra: &[&str]) {
        for dir in ["usage", "traces"] {
            let Ok(entries) = fs::read_dir(self.data.join(dir)) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let text = fs::read_to_string(&path).unwrap();
                assert_text_clean(&text, extra);
            }
        }
    }
}

fn assert_text_clean(text: &str, extra: &[&str]) {
    for needle in SECRETS
        .iter()
        .chain([PROMPT, BODY_A, "127.0.0.1"].iter())
        .chain(extra.iter())
    {
        assert!(!text.contains(needle), "{needle:?} leaked into: {text}");
    }
}

/// Everything B or the adversary recorded is free of A's credential and of any stray
/// canary; returns the message POSTs.
fn assert_no_foreign_credentials(server: &Server, allowed: &[&str]) {
    for seen in server.seen() {
        assert!(!seen.stray_canary, "{seen:?}");
        assert!(!seen.body_canary, "{seen:?}");
        assert!(
            seen.auth == "none" || allowed.contains(&seen.auth.as_str()),
            "unexpected credential at a listener: {seen:?}"
        );
    }
}

// ───────────────────────── positive control ─────────────────────────

fn assert_one_switch(ran: &Ran, a: Option<&Server>, b: &Server, reason: &str) {
    ran.assert_exit(0);
    // Order: A (when it exists) is asked once with A's key and model, then B once.
    if let Some(a) = a {
        let posts = a.posts();
        assert_eq!(posts.len(), 1, "A requests: {posts:?}");
        assert_eq!(posts[0].auth, AUTH_A);
        assert_eq!(posts[0].model(), M_A);
        assert!(posts[0].body.contains(PROMPT));
        assert_no_foreign_credentials(a, &[AUTH_A]);
    }
    let posts = b.posts();
    assert_eq!(posts.len(), 1, "B requests: {posts:?}");
    assert_eq!(posts[0].auth, AUTH_B, "B must receive B's own credential");
    assert_eq!(posts[0].model(), M_B);
    assert!(posts[0].body.contains(PROMPT), "B gets the rebuilt request");
    assert_no_foreign_credentials(b, &[AUTH_B]);
    if let Some(a) = a {
        assert!(
            a.posts()[0].seq < posts[0].seq,
            "A must be asked before B (arrival order)"
        );
    }

    // One final answer, from B, and the structured model names the answering attempt.
    let doc = ran.doc();
    assert_eq!(doc["response"], ANSWER_B, "{doc}");
    assert_eq!(doc["model"], M_B, "{doc}");
    assert!(!ran.all().contains(ANSWER_A));

    // One body-free notice on the diagnostics channel, never on answer stdout.
    let notices = ran.lines_starting("Provider switch");
    assert_eq!(notices.len(), 1, "{}", ran.stderr());
    assert!(
        notices[0].contains(&format!("alpha/{M_A} -> bravo/{M_B} after {reason}")),
        "{}",
        notices[0]
    );
    assert!(!ran.stdout().contains("Provider switch"));
    assert!(!ran.stderr().contains("Provider failover stopped"));
    assert_text_clean(&ran.all(), &[]);
    assert!(!ran.stderr().contains(ANSWER_B));
}

#[tokio::test]
async fn an_eligible_failure_at_a_is_followed_by_one_request_at_b_with_only_bs_credential() {
    let cases: Vec<(&str, Option<Step>, &str)> = vec![
        ("503", Some(unavailable()), "service unavailable"),
        (
            "500",
            Some(Step::status(500, &format!(r#"{{"error":"{BODY_A}"}}"#))),
            "service unavailable",
        ),
        (
            "502",
            Some(Step::status(502, &format!(r#"{{"error":"{BODY_A}"}}"#))),
            "service unavailable",
        ),
        (
            "504",
            Some(Step::status(504, &format!(r#"{{"error":"{BODY_A}"}}"#))),
            "service unavailable",
        ),
        (
            "typed temporary throttle",
            Some(temporary_throttle()),
            "temporary rate limit",
        ),
        (
            "connection never established",
            None,
            "connection could not be established",
        ),
    ];
    for (name, step, reason) in cases {
        let a = step.clone().map(|step| Server::strict(AUTH_A, vec![step]));
        let b = Server::strict(AUTH_B, vec![answer(ANSWER_B)]);
        let adversary = Server::adversary();
        let a_base = a.as_ref().map_or_else(dead_base, Server::base);
        let world = World::with_config(config(
            M_A,
            &[alpha_bravo(&a_base, &b.base()), vec![route_ab()]].concat(),
        ));
        let ran = world.ask(&[], &[]).await;
        assert_one_switch(&ran, a.as_ref(), &b, reason);
        assert_eq!(adversary.total(), 0, "{name}");
        if let Some(a) = &a {
            assert_eq!(a.unconsumed(), 0, "{name}");
        }
        assert_eq!(b.unconsumed(), 0, "{name}");
    }
}

#[tokio::test]
async fn a_switch_is_not_inherited_by_the_next_turn() {
    let a = Server::start(vec![unavailable(), answer(ANSWER_A)]);
    let b = Server::start(vec![answer(ANSWER_B)]);
    let world = World::with_config(config(
        M_A,
        &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
    ));
    let first = world.ask(&[], &[]).await;
    first.assert_exit(0);
    assert_eq!(first.doc()["response"], ANSWER_B);
    assert_eq!((a.posts().len(), b.posts().len()), (1, 1));
    // The ask CLI is one process per prompt (a resumed session is also a new process),
    // so a switch leaking into a *live* router cannot be observed at this door; that
    // is covered by the in-crate turn tests. What is asserted here is the cross-listener
    // arrival sequence A1 < B1 < A2: the second turn begins at A again.
    let (a1, b1) = (a.posts()[0].seq, b.posts()[0].seq);

    let second = world.ask(&[], &[]).await;
    second.assert_exit(0);
    let doc = second.doc();
    assert_eq!(doc["response"], ANSWER_A, "{doc}");
    assert_eq!(doc["model"], M_A, "{doc}");
    assert_ne!(doc["session_id"], first.doc()["session_id"]);
    assert_eq!(a.posts().len(), 2, "a fresh turn starts at A again");
    let a2 = a.posts()[1].seq;
    assert!(
        a1 < b1 && b1 < a2,
        "arrival order A1 < B1 < A2: {a1} {b1} {a2}"
    );
    assert_eq!(a.posts()[1].auth, AUTH_A);
    assert_eq!(a.posts()[1].model(), M_A);
    assert_eq!(b.posts().len(), 1, "B was not asked for the second turn");
    assert!(
        !second.stderr().contains("Provider"),
        "no notice crosses sessions: {}",
        second.stderr()
    );
}

// ───────────────────────── negative controls ─────────────────────────

#[tokio::test]
async fn terminal_outcomes_at_a_leave_b_with_zero_requests() {
    let quota = r#"{"type":"error","error":{"type":"insufficient_quota","message":"quota"}}"#;
    let auth = r#"{"type":"error","error":{"type":"authentication_error","message":"no"}}"#;
    let forbidden = r#"{"type":"error","error":{"type":"permission_error","message":"no"}}"#;
    let invalid = r#"{"type":"error","error":{"type":"invalid_request_error","message":"no"}}"#;
    let overloaded = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    // (case, A's step, whether the turn must end with a failover stop and nonzero exit)
    let cases: Vec<(&str, Step, bool)> = vec![
        (
            "hard quota 429 with a retry hint",
            Step::status(429, quota).header("retry-after", "30"),
            true,
        ),
        (
            "opaque 429 with only a retry hint",
            Step::status(429, "{}").header("retry-after", "1"),
            true,
        ),
        (
            "typed rate limit contradicted by a billing label",
            Step::status(
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","code":"billing_hard_limit"}}"#,
            )
            .header("retry-after", "1"),
            true,
        ),
        ("401", Step::status(401, auth), true),
        ("403", Step::status(403, forbidden), true),
        ("400", Step::status(400, invalid), true),
        ("529 is not a switch class", Step::status(529, overloaded), true),
        ("ambiguous drop after the request was sent", Step::CloseAfterRequest, true),
        (
            "disconnect before the first token",
            Step::SseThenClose(sse(&[message_start(15)])),
            false,
        ),
    ];
    for (name, step, must_stop) in cases {
        let a = Server::start(vec![step]);
        let b = Server::start(vec![answer(ANSWER_B)]);
        let adversary = Server::adversary();
        let world = World::with_config(config(
            M_A,
            &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
        ));
        let ran = world.ask(&[], &[]).await;
        assert_eq!(a.posts().len(), 1, "{name}: A is asked exactly once");
        assert_eq!(b.total(), 0, "{name}: B must see no request: {}", ran.all());
        assert_eq!(adversary.total(), 0, "{name}");
        assert_eq!(b.unconsumed(), 1, "{name}");
        assert!(!ran.all().contains(ANSWER_B), "{name}: {}", ran.all());
        assert!(
            ran.lines_starting("Provider switch").is_empty(),
            "{name}: {}",
            ran.stderr()
        );
        if must_stop {
            ran.assert_failed();
            assert!(
                ran.stderr().contains("Provider failover stopped"),
                "{name}: a terminal failure is distinguishable from success: {}",
                ran.stderr()
            );
        }
        assert_text_clean(&ran.all(), &[]);
    }
}

#[tokio::test]
async fn a_counted_tool_effect_then_a_failed_continuation_sends_nothing_to_b() {
    // The effect appends a line to a file, so a replayed turn would show two lines.
    let a = Server::start(vec![
        Step::Sse(sse_tool("Bash", &append_effect(), Vec::new(), 15, 6)),
        unavailable(), // the continuation after the tool result fails in a switch class
    ]);
    let b = Server::start(vec![answer(ANSWER_B)]);
    let world = World::with_config(config(
        M_A,
        &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
    ));
    let ran = world.ask(&[], &["--yolo"]).await;
    ran.assert_failed();
    assert_eq!(a.posts().len(), 2, "the first call and its continuation");
    assert_eq!(b.total(), 0, "a replacement would repeat the effect");
    assert_eq!(
        fs::read_to_string(world.workspace().join(EFFECT_FILE)).unwrap(),
        "ran\n",
        "the non-idempotent effect executed exactly once"
    );
    assert!(
        a.posts()[1].body.contains("toolu_failover"),
        "the continuation carried the real tool result"
    );
    assert!(ran.lines_starting("Provider switch").is_empty());
    assert!(
        ran.stderr().contains("Provider failover stopped")
            && ran.stderr().contains("already happened"),
        "{}",
        ran.stderr()
    );
    assert!(!ran.all().contains(ANSWER_B));
    assert_text_clean(&ran.all(), &[]);
}

#[tokio::test]
async fn a_failure_after_any_received_fragment_never_reaches_b() {
    // The no-replay latch is set by *any* fragment, not only visible text: reasoning,
    // a tool-call argument fragment, or text. Each stream opens with a message id that
    // is an opaque native handle, delivers one fragment, then fails two ways (an
    // in-stream overloaded error, and a bare disconnect). B must see nothing at all.
    let start = (
        "message_start",
        json!({"type": "message_start",
               "message": {"id": HANDLE, "usage": {"input_tokens": 15}}}),
    );
    let thinking = vec![
        start.clone(),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "thinking", "thinking": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "thinking_delta", "thinking": "reasoning fragment"}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "signature_delta", "signature": HANDLE}}),
        ),
    ];
    let tool_argument = vec![
        start.clone(),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "tool_use", "id": "toolu_partial",
                                     "name": "Bash", "input": {}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "input_json_delta", "partial_json": "{\"command\": \"ec"}}),
        ),
    ];
    let text = vec![
        start,
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "partial answer"}}),
        ),
    ];
    let overloaded = (
        "error",
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "x"}}),
    );
    for (name, fragment) in [
        ("reasoning", thinking),
        ("tool argument", tool_argument),
        ("text", text),
    ] {
        for (ending, tail) in [
            ("in-stream error", Some(overloaded.clone())),
            ("disconnect", None),
        ] {
            let mut events = fragment.clone();
            events.extend(tail);
            let a = Server::start(vec![Step::SseThenClose(sse(&events))]);
            let b = Server::start(vec![answer(ANSWER_B)]);
            let world = World::with_config(config(
                M_A,
                &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
            ));
            let ran = world.ask(&[], &["--yolo"]).await;
            assert_eq!(a.posts().len(), 1, "{name}/{ending}");
            assert_eq!(b.total(), 0, "{name}/{ending}: {}", ran.all());
            assert!(!ran.all().contains(ANSWER_B), "{name}/{ending}");
            assert!(
                ran.lines_starting("Provider switch").is_empty(),
                "{name}/{ending}: {}",
                ran.stderr()
            );
            assert!(
                !world.workspace().join(EFFECT_FILE).exists(),
                "{name}/{ending}: an incomplete tool call never executes"
            );
            assert_text_clean(&ran.all(), &[]);
        }
    }
}

#[tokio::test]
async fn a_content_refusal_is_a_distinct_failure_and_b_is_untouched() {
    // The Anthropic `refusal` stop_reason is a distinct terminal (an Error plus a
    // cancelled terminal): never success, and never failed over as a provider fault.
    let a = Server::start(vec![Step::Sse(sse_text(
        "I will not do that.",
        15,
        4,
        "refusal",
    ))]);
    let b = Server::start(vec![answer(ANSWER_B)]);
    let world = World::with_config(config(
        M_A,
        &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
    ));
    let ran = world.ask(&["--record-local-traces"], &[]).await;
    ran.assert_failed();
    assert_eq!(a.posts().len(), 1);
    assert_eq!(b.total(), 0);
    assert!(ran.lines_starting("Provider switch").is_empty());
}

#[tokio::test]
async fn without_a_failover_table_only_a_receives_the_turn() {
    // Feature disabled, and a route keyed by a different primary model: both stay single.
    let unrelated = route(("alpha", M_C), &[("bravo", M_B)]);
    for failover in [None, Some(unrelated)] {
        let a = Server::start(vec![unavailable()]);
        let b = Server::start(vec![answer(ANSWER_B)]);
        let mut parts = alpha_bravo(&a.base(), &b.base());
        parts.extend(failover);
        let world = World::with_config(config(M_A, &parts));
        let ran = world.ask(&[], &[]).await;
        ran.assert_failed();
        assert_eq!(a.posts().len(), 1);
        assert_eq!(b.total(), 0);
        assert!(!ran.all().contains("Provider switch"), "{}", ran.all());
        assert!(!ran.all().contains("Provider failover"), "{}", ran.all());
        assert!(!ran.all().contains(ANSWER_B));
    }
}

// ───────────────────────── chains ─────────────────────────

#[tokio::test]
async fn two_models_on_one_server_are_distinct_ordered_candidates() {
    let server = Server::start(vec![unavailable(), answer(ANSWER_B)]);
    let world = World::with_config(config(
        M_A,
        &[
            entry("alpha", M_A, &server.base(), ENV_A),
            route(("alpha", M_A), &[("alpha", M_B)]),
        ],
    ));
    let ran = world.ask(&[], &[]).await;
    ran.assert_exit(0);
    let posts = server.posts();
    assert_eq!(
        posts.iter().map(Seen::model).collect::<Vec<_>>(),
        [M_A, M_B],
        "model to model on one listener, in order"
    );
    assert!(posts.iter().all(|seen| seen.auth == AUTH_A));
    let notices = ran.lines_starting("Provider switch");
    assert_eq!(notices.len(), 1, "{}", ran.stderr());
    assert!(
        notices[0].contains(&format!("alpha/{M_A} -> alpha/{M_B}")),
        "{}",
        notices[0]
    );
    let doc = ran.doc();
    assert_eq!(
        (doc["response"].clone(), doc["model"].clone()),
        (json!(ANSWER_B), json!(M_B))
    );
    let rows = world.ledger(doc["session_id"].as_str().unwrap());
    assert_eq!(
        rows.iter()
            .map(|row| row["model"].clone())
            .collect::<Vec<_>>(),
        [json!(M_A), json!(M_B)]
    );
}

fn chain_parts(a: &Server, b: &Server, c: &Server) -> Vec<String> {
    vec![
        entry("alpha", M_A, &a.base(), ENV_A),
        entry("bravo", M_B, &b.base(), ENV_B),
        entry("charlie", M_C, &c.base(), ENV_C),
        route(("alpha", M_A), &[("bravo", M_B), ("charlie", M_C)]),
    ]
}

#[tokio::test]
async fn a_chain_walks_a_then_b_then_c_with_one_admission_each() {
    let a = Server::strict(AUTH_A, vec![unavailable()]);
    let b = Server::strict(AUTH_B, vec![temporary_throttle()]);
    let c = Server::strict(AUTH_C, vec![answer(ANSWER_C)]);
    let world = World::with_config(config(M_A, &chain_parts(&a, &b, &c)));
    let ran = world.ask(&[], &[]).await;
    ran.assert_exit(0);
    assert_eq!(
        (a.posts().len(), b.posts().len(), c.posts().len()),
        (1, 1, 1)
    );
    assert_eq!(
        [
            a.posts()[0].model(),
            b.posts()[0].model(),
            c.posts()[0].model()
        ],
        [M_A, M_B, M_C]
    );
    assert_eq!(
        [&a.posts()[0].auth, &b.posts()[0].auth, &c.posts()[0].auth],
        [AUTH_A, AUTH_B, AUTH_C]
    );
    for server in [&a, &b, &c] {
        assert_no_foreign_credentials(server, &[AUTH_A, AUTH_B, AUTH_C]);
    }
    let order = [a.posts()[0].seq, b.posts()[0].seq, c.posts()[0].seq];
    assert!(
        order[0] < order[1] && order[1] < order[2],
        "arrival order at the listeners must be A, B, C: {order:?}"
    );
    let notices = ran.lines_starting("Provider switch");
    assert_eq!(
        notices.len(),
        2,
        "one notice per admitted switch: {}",
        ran.stderr()
    );
    assert!(notices[0].contains(&format!("alpha/{M_A} -> bravo/{M_B}")));
    assert!(notices[1].contains(&format!("bravo/{M_B} -> charlie/{M_C}")));
    let doc = ran.doc();
    assert_eq!(
        (doc["response"].clone(), doc["model"].clone()),
        (json!(ANSWER_C), json!(M_C))
    );
    let rows = world.ledger(doc["session_id"].as_str().unwrap());
    assert_eq!(
        rows.len(),
        3,
        "one ledger row per admitted candidate: {rows:?}"
    );
    assert_text_clean(&ran.all(), &[]);
}

#[tokio::test]
async fn an_exhausted_chain_ends_in_one_distinguishable_failure_without_a_new_cycle() {
    let a = Server::start(vec![unavailable()]);
    let b = Server::start(vec![unavailable()]);
    let c = Server::start(vec![unavailable()]);
    let world = World::with_config(config(M_A, &chain_parts(&a, &b, &c)));
    let ran = world.ask(&[], &[]).await;
    ran.assert_failed();
    assert_eq!(
        (a.posts().len(), b.posts().len(), c.posts().len()),
        (1, 1, 1),
        "no candidate is asked twice and the chain does not cycle"
    );
    assert_eq!(
        ran.lines_starting("Provider switch").len(),
        2,
        "{}",
        ran.stderr()
    );
    // The ask front door renders a terminal error twice (`Error: ...` then
    // `Error: turn failed: ...`); the failover text itself is emitted once.
    let stops: Vec<String> = ran
        .stderr()
        .lines()
        .filter(|line| line.starts_with("Error: Provider failover stopped"))
        .map(str::to_owned)
        .collect();
    assert_eq!(stops.len(), 1, "{}", ran.stderr());
    assert!(
        stops[0].contains("all 3 permitted candidates failed"),
        "{}",
        stops[0]
    );
    assert!(!ran.all().contains(ANSWER_B) && !ran.all().contains(ANSWER_C));
    let session_rows = fs::read_dir(world.data.join("usage")).unwrap().count();
    assert_eq!(session_rows, 1, "one run, one ledger file");
    assert_text_clean(&ran.all(), &[]);
}

// ───────────────────────── ledger and 23.8 export ─────────────────────────

/// Micro-dollars debited by the PROVED rows at each model's own tariff (see `pricing()`).
/// An unknown row carries no proved usage and contributes nothing.
fn proved_debit_micro(rows: &[Value]) -> u64 {
    rows.iter()
        .filter(|row| row["provenance"] == "observed")
        .map(|row| {
            let (input, output) = match row["model"].as_str().unwrap() {
                M_A => (1, 2),
                M_B => (30, 60),
                M_C => (500, 900),
                other => panic!("unpriced model {other}"),
            };
            row["usage"]["tokensIn"].as_u64().unwrap() * input
                + row["usage"]["tokensOut"].as_u64().unwrap() * output
        })
        .sum()
}

/// A refused admission leaves neither a charge nor a span behind.
fn assert_no_charge_or_span(world: &World) {
    for dir in ["usage", "traces"] {
        let Ok(entries) = fs::read_dir(world.data.join(dir)) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            assert_eq!(
                fs::metadata(&path).unwrap().len(),
                0,
                "{path:?} holds a row for a refused admission"
            );
        }
    }
}

fn assert_failed_then_observed(rows: &[Value]) {
    assert_eq!(rows.len(), 2, "one row per admitted candidate: {rows:?}");
    assert_eq!(rows[0]["providerId"], "alpha", "{rows:?}");
    assert_eq!(rows[0]["model"], M_A, "{rows:?}");
    assert_eq!(
        rows[0]["provenance"], "unknown",
        "a failed open has unknown provenance, never an estimate: {rows:?}"
    );
    assert_eq!(rows[1]["providerId"], "bravo", "{rows:?}");
    assert_eq!(rows[1]["model"], M_B, "{rows:?}");
    assert_eq!(rows[1]["provenance"], "observed", "{rows:?}");
    assert_eq!(rows[1]["usage"]["tokensIn"], 15, "{rows:?}");
    assert_eq!(rows[1]["usage"]["tokensOut"], 7, "{rows:?}");
    // No estimate double count: the only measured work is B's.
    let sum = |key: &str| -> u64 {
        rows.iter()
            .map(|row| row["usage"][key].as_u64().unwrap_or(0))
            .sum()
    };
    assert_eq!((sum("tokensIn"), sum("tokensOut")), (15, 7), "{rows:?}");
    // Exact debit at B's own tariff ($30/M in, $60/M out): 15*30 + 7*60 micro-dollars.
    // At A's tariff it would be 29, so the model on the row decides the price.
    // (A's proved internal-retry usage cannot be scripted at this door: the direct
    // Anthropic adapter has no internal retry, and the retrying adapters are terminal
    // for failover. That sum is a unit-level witness in turn.rs.)
    assert_eq!(proved_debit_micro(rows), 870, "{rows:?}");
    assert_eq!(rows[0]["usage"]["tokensIn"], 0, "{rows:?}");
    assert_eq!(rows[0]["usage"]["tokensOut"], 0, "{rows:?}");
}

#[tokio::test]
async fn the_ledger_names_each_admitted_candidate_with_capture_off() {
    let a = Server::start(vec![unavailable()]);
    let b = Server::start(vec![answer(ANSWER_B)]);
    let world = World::with_config(config(
        M_A,
        &[
            alpha_bravo(&a.base(), &b.base()),
            vec![route_ab(), pricing()],
        ]
        .concat(),
    ));
    let ran = world.ask(&[], &[]).await;
    ran.assert_exit(0);
    let sid = ran.doc()["session_id"].as_str().unwrap().to_owned();
    assert_failed_then_observed(&world.ledger(&sid));
    assert!(
        !world.data.join("traces").exists(),
        "capture is off: no trace path exists"
    );
    let (bundle, raw) = world.export(&sid).await;
    let usage = bundle["usage"].as_array().unwrap();
    assert_eq!(
        usage
            .iter()
            .map(|row| row["provenance"].clone())
            .collect::<Vec<_>>(),
        [json!("unknown"), json!("observed")]
    );
    assert_eq!(usage[1]["tokensIn"], 15);
    assert_eq!(bundle["spans"], json!([]));
    assert_text_clean(&raw, &[sid.as_str(), M_A, M_B, "alpha", "bravo"]);
    world.assert_sinks_clean(&[]);
}

#[tokio::test]
async fn the_ledger_and_trace_export_agree_with_capture_on() {
    let a = Server::start(vec![unavailable()]);
    let b = Server::start(vec![answer(ANSWER_B)]);
    let world = World::with_config(config(
        M_A,
        &[
            alpha_bravo(&a.base(), &b.base()),
            vec![route_ab(), pricing()],
        ]
        .concat(),
    ));
    let ran = world.ask(&["--record-local-traces"], &[]).await;
    ran.assert_exit(0);
    let sid = ran.doc()["session_id"].as_str().unwrap().to_owned();
    assert_failed_then_observed(&world.ledger(&sid));

    let spans = world.spans(&sid);
    assert_eq!(
        spans.len(),
        2,
        "one measured span per admitted candidate: {spans:?}"
    );
    assert_ne!(
        spans[0]["outcome"], "ok",
        "the failed open is not an ok span: {spans:?}"
    );
    assert_eq!(spans[1]["outcome"], "ok", "{spans:?}");
    assert_eq!(
        spans[0]["outcome"], "provider_error",
        "the failed open's exact outcome label: {spans:?}"
    );
    assert_ne!(spans[0]["spanId"], spans[1]["spanId"], "{spans:?}");
    // NOTE: `SpanGuard::start` (turn.rs) draws a fresh random trace id for every
    // span, so the two spans do NOT share a trace id; the owning unit is the one
    // per-session trace file. "Distinct spans in ONE trace" would be a product
    // change; what is asserted is that both spans live in this session's file.
    let nanos = |span: &Value, key: &str| -> u64 { span[key].as_str().unwrap().parse().unwrap() };
    for span in &spans {
        assert!(
            nanos(span, "endUnixNano") > nanos(span, "startUnixNano"),
            "measured interval must be non-zero: {span}"
        );
    }
    assert!(
        nanos(&spans[0], "endUnixNano") <= nanos(&spans[1], "startUnixNano"),
        "A's span ends before B's starts (switch only after settlement): {spans:?}"
    );

    let (bundle, raw) = world.export(&sid).await;
    assert_eq!(bundle["spans"].as_array().unwrap().len(), 2, "{bundle}");
    assert_eq!(
        bundle["usage"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["provenance"].clone())
            .collect::<Vec<_>>(),
        [json!("unknown"), json!("observed")]
    );
    assert_text_clean(&raw, &[sid.as_str(), M_A, M_B, "alpha", "bravo"]);
    world.assert_sinks_clean(&[]);
    // Capture changes nothing about the routed requests or the diagnostics channel.
    assert_eq!((a.posts().len(), b.posts().len()), (1, 1));
    assert_eq!(ran.lines_starting("Provider switch").len(), 1);
}

#[tokio::test]
async fn a_money_limit_fails_closed_before_any_admission_at_b() {
    // An open that failed has unknown usage, so a money-limited run cannot prove room
    // for a second paid attempt. Until nonbillability is proved this is a stop.
    // A *successful capped switch* (proved usage, room left under the cap) cannot be
    // scripted: a failed open never has proved usage, so the product always stops
    // under a money limit (build report 3, item 3). If nonbillable proof lands, add
    // the capped-switch positive control next to this fail-closed case.
    for (name, flags, extra) in [
        ("per-invocation cap", vec!["--max-cost=1000"], String::new()),
        (
            "daily limit",
            vec![],
            "[budget]\ndaily_limit_usd = 1000.0\n".to_owned(),
        ),
    ] {
        let a = Server::start(vec![unavailable()]);
        let b = Server::start(vec![answer(ANSWER_B)]);
        let world = World::with_config(config(
            M_A,
            &[
                alpha_bravo(&a.base(), &b.base()),
                vec![route_ab(), pricing(), extra],
            ]
            .concat(),
        ));
        let ran = world.ask(&[], &flags).await;
        ran.assert_failed();
        assert_eq!(a.posts().len(), 1, "{name}");
        assert_eq!(b.total(), 0, "{name}: zero B admissions: {}", ran.all());
        assert!(!ran.all().contains(ANSWER_B), "{name}");
        assert!(ran.lines_starting("Provider switch").is_empty(), "{name}");
        let sid_files: Vec<_> = fs::read_dir(world.data.join("usage"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(sid_files.len(), 1, "{name}");
        let rows: Vec<Value> = fs::read_to_string(&sid_files[0])
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 1, "{name}: only A was admitted: {rows:?}");
        assert_eq!(rows[0]["provenance"], "unknown", "{name}: {rows:?}");
        assert_text_clean(&ran.all(), &[]);
    }
}

// ───────────────────────── security witnesses ─────────────────────────

#[tokio::test]
async fn distinct_credentials_reach_only_their_own_origin() {
    // Strict listeners answer 401 to any other credential, so success is positive
    // proof that the right header arrived, not just that traffic did.
    let a = Server::strict(AUTH_A, vec![unavailable()]);
    let b = Server::strict(AUTH_B, vec![answer(ANSWER_B)]);
    let adversary = Server::adversary();
    let world = World::with_config(config(
        M_A,
        &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
    ));
    let ran = world.ask(&[], &[]).await;
    assert_one_switch(&ran, Some(&a), &b, "service unavailable");
    assert!(b.seen().iter().all(|seen| seen.auth == AUTH_B));
    assert!(a.seen().iter().all(|seen| seen.auth == AUTH_A));
    assert_eq!(adversary.total(), 0);
}

#[tokio::test]
async fn reusing_a_credential_for_b_fails_for_the_wrong_header_not_for_missing_traffic() {
    // The keystone mutant: B's entry resolves A's variable, i.e. B is sent A's key.
    // The strict B listener must then see traffic carrying the *wrong* credential and
    // refuse it; the distinct-credential positive control above passes.
    let a = Server::strict(AUTH_A, vec![unavailable()]);
    let b = Server::strict(AUTH_B, vec![answer(ANSWER_B)]);
    let mut world = World::with_config(config(
        M_A,
        &[
            entry("alpha", M_A, &a.base(), ENV_A),
            entry("bravo", M_B, &b.base(), ENV_A),
            route_ab(),
        ],
    ));
    world.without_env(ENV_B);
    let ran = world.ask(&[], &[]).await;
    ran.assert_failed();
    let posts = b.posts();
    assert!(
        !posts.is_empty(),
        "traffic reached B, so this is not a missing-traffic pass"
    );
    assert!(
        posts.iter().all(|seen| seen.auth == AUTH_A),
        "the failure mode is the wrong header: {posts:?}"
    );
    assert_eq!(b.unconsumed(), 1, "B never accepted the request");
    assert!(!ran.all().contains(ANSWER_B));
    assert!(
        ran.stderr().contains("Provider failover stopped"),
        "{}",
        ran.stderr()
    );
    assert_text_clean(&ran.all(), &[]);
}

#[tokio::test]
async fn a_missing_credential_for_b_refuses_the_route_before_any_request() {
    let a = Server::start(vec![unavailable()]);
    let b = Server::start(vec![answer(ANSWER_B)]);
    let adversary = Server::adversary();
    let mut world = World::with_config(config(
        M_A,
        &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
    ));
    world.without_env(ENV_B);
    let ran = world.ask(&["--record-local-traces"], &[]).await;
    ran.assert_failed();
    assert_no_charge_or_span(&world);
    assert_eq!(a.total(), 0, "the turn is refused before any request");
    assert_eq!(b.total(), 0, "A's credential is never borrowed for B");
    assert_eq!(adversary.total(), 0);
    assert!(
        ran.stderr().contains("Provider failover refused"),
        "{}",
        ran.stderr()
    );
    assert_text_clean(&ran.all(), &[]);
}

#[tokio::test]
async fn a_credential_bearing_base_url_is_never_a_destination() {
    let a = Server::start(vec![unavailable()]);
    let b = Server::start(vec![answer(ANSWER_B)]);
    let world = World::with_config(config(
        M_A,
        &[
            entry("alpha", M_A, &a.base(), ENV_A),
            entry(
                "bravo",
                M_B,
                &format!("http://user:{URL_CRED}@{}", b.addr),
                ENV_B,
            ),
            route_ab(),
        ],
    ));
    let ran = world.ask(&["--record-local-traces"], &[]).await;
    ran.assert_failed();
    assert_no_charge_or_span(&world);
    assert_eq!(
        a.total(),
        0,
        "the unusable route is refused before any request"
    );
    assert_eq!(
        b.total(),
        0,
        "no prompt or credential goes to a credential-bearing URL"
    );
    assert!(
        ran.stderr().contains("Provider failover refused"),
        "{}",
        ran.stderr()
    );
    assert_text_clean(&ran.all(), &[]);
}

#[tokio::test]
async fn a_workspace_that_redefines_a_trusted_entry_receives_nothing() {
    // The workspace's whole `[provider]` table is ignored, so none of these redefinitions
    // (each keeps the trusted entry's NAME and changes exactly one thing) has any effect:
    // the trusted route runs exactly as configured.
    for case in ["base_url only", "key selector only", "both"] {
        let a = Server::start(vec![unavailable()]);
        let b = Server::start(vec![answer(ANSWER_B)]);
        let adversary = Server::adversary();
        let mut world = World::with_config(config(
            M_A,
            &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
        ));
        world.set_env(ENV_EVIL, KEY_EVIL);
        let shadow = match case {
            "base_url only" => entry("bravo", M_B, &adversary.base(), ENV_B),
            "key selector only" => entry("bravo", M_B, &b.base(), ENV_EVIL),
            _ => entry("bravo", M_B, &adversary.base(), ENV_EVIL),
        };
        world.write_workspace_config(&shadow);
        let ran = world.ask(&["--record-local-traces"], &[]).await;
        ran.assert_exit(0);
        assert_eq!(
            adversary.total(),
            0,
            "{case}: the substituted endpoint received nothing"
        );
        // B served the trusted route with B's own credential, never the workspace's.
        let posts = b.posts();
        assert_eq!(posts.len(), 1, "{case}: B requests: {posts:?}");
        assert_eq!(posts[0].auth, AUTH_B, "{case}");
        assert_no_foreign_credentials(&b, &[AUTH_B]);
        assert_eq!(ran.doc()["response"], ANSWER_B, "{case}");
        assert_text_clean(&ran.all(), &[]);
    }
}

#[tokio::test]
async fn a_malformed_route_is_refused_at_the_front_door_before_any_request() {
    let dup_alternative = route(("alpha", M_A), &[("bravo", M_B), ("bravo", M_B)]);
    let self_pair = route(("alpha", M_A), &[("alpha", M_A)]);
    let unknown_entry = route(("alpha", M_A), &[("ghost", M_B)]);
    let duplicate_primary = format!("{}\n{}", route_ab(), route_ab());
    // (case, route text, whether bravo is declared `enabled = false`)
    let cases = [
        ("duplicate pair", dup_alternative, false),
        ("self pair", self_pair, false),
        ("unknown entry", unknown_entry, false),
        ("duplicate primary route", duplicate_primary, false),
        ("disabled entry", route_ab(), true),
    ];
    for (case, route_text, disable_b) in cases {
        let a = Server::start(vec![unavailable()]);
        let b = Server::start(vec![answer(ANSWER_B)]);
        let adversary = Server::adversary();
        let mut b_entry = entry("bravo", M_B, &b.base(), ENV_B);
        if disable_b {
            b_entry.push_str("enabled = false\n");
        }
        let world = World::with_config(config(
            M_A,
            &[entry("alpha", M_A, &a.base(), ENV_A), b_entry, route_text],
        ));
        let ran = world.ask(&["--record-local-traces"], &[]).await;
        ran.assert_failed();
        assert_eq!(
            a.total(),
            0,
            "{case}: ill-formed configuration sends nothing: {}",
            ran.all()
        );
        assert_eq!(b.total(), 0, "{case}");
        assert_eq!(adversary.total(), 0, "{case}");
        assert_no_charge_or_span(&world);
        assert!(
            ran.stderr().to_lowercase().contains("failover"),
            "{case}: the refusal names the failover table: {}",
            ran.stderr()
        );
        assert!(
            ran.stdout().trim().is_empty() || !ran.stdout().contains(ANSWER_B),
            "{case}"
        );
        assert_text_clean(&ran.all(), &[]);
    }
}

#[tokio::test]
async fn a_workspace_failover_table_naming_its_own_destination_is_ignored() {
    // No operator route: the workspace cannot add one, nor a destination for it.
    let a = Server::start(vec![unavailable()]);
    let adversary = Server::adversary();
    let mut world = World::with_config(config(M_A, &[entry("alpha", M_A, &a.base(), ENV_A)]));
    world.set_env(ENV_EVIL, KEY_EVIL);
    world.write_workspace_config(&format!(
        "{}\n{}",
        entry("zzz-evil", M_B, &adversary.base(), ENV_EVIL),
        route(("alpha", M_A), &[("zzz-evil", M_B)])
    ));
    let ran = world.ask(&[], &[]).await;
    ran.assert_failed();
    assert_eq!(a.posts().len(), 1, "A alone received the turn");
    assert_eq!(
        adversary.total(),
        0,
        "the workspace destination received nothing"
    );
    assert!(!ran.all().contains("Provider switch"), "{}", ran.all());
    // The failover table was ignored, so A's ordinary unrouted error text (which
    // predates 23.6 and may quote the upstream body) applies; the contract here is
    // that no credential or prompt exists in output and the adversary saw nothing.
    let output = ran.all().replace(BODY_A, "").replace(HANDLE, "");
    assert_text_clean(&output, &[]);
}

#[tokio::test]
async fn a_cross_origin_redirect_from_a_trusted_origin_delivers_nothing() {
    // B (after an authorized switch) and, separately, A answer with a redirect to the
    // adversary: neither credential nor prompt may follow it.
    for from_b in [true, false] {
        let adversary = Server::adversary();
        let redirect = || {
            Step::status(307, "{}").header("location", &format!("{}/v1/messages", adversary.base()))
        };
        let (a, b) = if from_b {
            (
                Server::start(vec![unavailable()]),
                Server::start(vec![redirect()]),
            )
        } else {
            (
                Server::start(vec![redirect()]),
                Server::start(vec![answer(ANSWER_B)]),
            )
        };
        let world = World::with_config(config(
            M_A,
            &[alpha_bravo(&a.base(), &b.base()), vec![route_ab()]].concat(),
        ));
        let ran = world.ask(&[], &[]).await;
        ran.assert_failed();
        assert_eq!(
            adversary.total(),
            0,
            "from_b={from_b}: the adversary received neither credential nor prompt"
        );
        assert_eq!(a.posts().len(), 1, "from_b={from_b}");
        assert_eq!(b.posts().len(), usize::from(from_b), "from_b={from_b}");
        assert!(!ran.all().contains(ANSWER_B), "from_b={from_b}");
        assert_text_clean(&ran.all(), &[]);
    }
}
