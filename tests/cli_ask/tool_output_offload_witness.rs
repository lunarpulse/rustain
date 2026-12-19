#![cfg(all(
    unix,
    target_os = "linux",
    feature = "tool-output-offload",
    feature = "sandbox",
    feature = "anthropic"
))]
//! Story 23.3 (D-73 hook-independent slice) — tool-output offload through the real
//! `rustain ask` front door.
//!
//! Every witness drives the pinned `rustain` binary (built with the default-off
//! `tool-output-offload` feature) as a subprocess with a cleared environment and private
//! per-test profile, config and data roots. The model is a scripted loopback listener
//! (plain `127.0.0.1` sockets, Anthropic Messages wire) that records every request body it
//! receives and chooses its reply from the request, so a "model" can issue the real `Read`,
//! `Bash` and `ReadToolOutput` tools, copy an issued reference out of the request it just
//! got, and page through a stored result. Nothing here reads a result back through an
//! in-memory store: the only evidence is what a provider request, the saved session files and
//! the exit status show.
//!
//! The product threshold is the fixed 64 KiB constant. Exact-size results are produced by the
//! real `Read` tool over a workspace file whose rendering is computed to the byte.
//!
//! The offload store is enabled only behind an enforcing sandbox that denies tool commands
//! the session-store namespace, so every witness needs Landlock (ABI 3). Without it the
//! test prints `SKIPPED ...` and returns; `RUSTAIN_REQUIRE_LANDLOCK=1` turns the skip into a
//! failure. A host that runs the tests but leaves offload disabled fails the first
//! "an oversized result got a reference" assertion, naming the process output.
//!
//! Witnesses (story AC in brackets):
//! * `[AC1]` exact T bytes inline / T+1 offloaded with a bounded excerpt, in one batch;
//! * `[AC2]` the reference and excerpt reach the next request; a fresh
//!   `rustain --session <id> ask` pairs both requests, rebuilds the result from pages
//!   (bytes, length and digest), reruns no producer and replays no full body;
//! * `[AC3]` a copied reference, or copied object files, give another session nothing; a
//!   deleted session reads nothing and its objects are reclaimed; an ordinary `Bash` child
//!   cannot read or write the store directory (workspace read is the control);
//! * `[AC4]` a credential-shaped result (AWS-shaped and Slack-token-like canaries) is
//!   withheld whole with no object created; `--dry-run` writes nothing; a cancelled turn
//!   leaves no readable reference.
//!
//! Not coverable at this door (see the hand-off note): hook-ordered settlement (AC1 hook
//! half), faulted body/receipt commit through `ask` (needs a production fault seam), rewind
//! and retained views (TUI), and the TUI/ACP/daemon front doors (AC6).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{DirBuilderExt, FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use rustain::domain::models::tool_output::OFFLOAD_THRESHOLD_DEFAULT_BYTES;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

#[allow(clippy::duplicate_mod)]
#[path = "../common/data_root_parent.rs"]
mod data_root_parent;

/// The product's fixed offload threshold: 64 KiB.
const T: usize = 64 * 1024;
/// Bytes of the original the excerpt may carry.
const EXCERPT: usize = 1024;
const KEY_ENV: &str = "OFFLOAD_WITNESS_KEY";
const KEY: &str = "OFFLOAD-WITNESS-NONSECRET-KEY";
const MODEL: &str = "claude-haiku-4-5";
const CONTROL_CANARY: &str = "WORKSPACE-CONTROL-CANARY-5521";

/// A skip must be loud; `RUSTAIN_REQUIRE_LANDLOCK=1` makes `require_landlock` panic instead.
fn landlock(test: &str) -> bool {
    if require_landlock(test, MIN_ABI) {
        return true;
    }
    eprintln!(
        "SKIPPED {test}: Landlock ABI {MIN_ABI} is unavailable; the offload store is enabled \
         only behind an enforcing sandbox (RUSTAIN_REQUIRE_LANDLOCK=1 makes this a failure)"
    );
    false
}

// ───────────────────────── scripted loopback model ─────────────────────────

enum Step {
    /// A complete SSE reply.
    Sse(String),
    /// Signal `arrived`, then hold the connection open until the client goes away.
    Hang(Arc<Notify>),
}

type Handler = Arc<dyn Fn(usize, &Value) -> Step + Send + Sync>;

struct Server {
    addr: SocketAddr,
    bodies: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Server {
    /// A listener that answers message POST number `i` with `handler(i, request_body)`.
    fn start(handler: impl Fn(usize, &Value) -> Step + Send + Sync + 'static) -> Self {
        let handler: Handler = Arc::new(handler);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (bodies, stop) = (bodies.clone(), stop.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let (handler, bodies, stop) = (handler.clone(), bodies.clone(), stop.clone());
                    thread::spawn(move || serve(stream, &handler, &bodies, &stop));
                }
            })
        };
        Self {
            addr,
            bodies,
            stop,
            thread: Some(thread),
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Every message request body, in arrival order.
    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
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

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn serve(mut stream: TcpStream, handler: &Handler, bodies: &Mutex<Vec<Value>>, stop: &AtomicBool) {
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
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    while buf.len() < head_end + content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    if !(method == "POST" && path.starts_with("/v1/messages")) {
        let _ = write!(
            stream,
            "HTTP/1.1 404 Scripted\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
        );
        return;
    }
    let body: Value = serde_json::from_slice(&buf[head_end..]).unwrap_or(Value::Null);
    let index = {
        let mut seen = bodies.lock().unwrap();
        seen.push(body.clone());
        seen.len() - 1
    };
    match handler(index, &body) {
        Step::Sse(sse) => {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{sse}"
            );
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        Step::Hang(arrived) => {
            arrived.notify_one();
            let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            let started = Instant::now();
            let mut scratch = [0u8; 256];
            while !stop.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(120) {
                match stream.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        }
    }
}

// ───────────────────────── Anthropic wire bodies ─────────────────────────

fn sse(events: &[(&str, Value)]) -> String {
    events
        .iter()
        .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
        .collect()
}

fn message_start() -> (&'static str, Value) {
    (
        "message_start",
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 15}}}),
    )
}

fn text_step(text: &str) -> Step {
    Step::Sse(sse(&[
        message_start(),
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
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                   "usage": {"output_tokens": 7}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]))
}

#[derive(Clone)]
struct Call {
    id: String,
    name: String,
    input: Value,
}

fn call(id: &str, name: &str, input: Value) -> Call {
    Call {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
    }
}

/// One assistant message carrying every call in `calls`, in order.
fn tools_step(calls: &[Call]) -> Step {
    let mut events = vec![message_start()];
    for (index, call) in calls.iter().enumerate() {
        events.push((
            "content_block_start",
            json!({"type": "content_block_start", "index": index,
                   "content_block": {"type": "tool_use", "id": call.id,
                                     "name": call.name, "input": {}}}),
        ));
        events.push((
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index,
                   "delta": {"type": "input_json_delta",
                             "partial_json": call.input.to_string()}}),
        ));
        events.push((
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
    }
    events.push((
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
               "usage": {"output_tokens": 9}}),
    ));
    events.push(("message_stop", json!({"type": "message_stop"})));
    Step::Sse(sse(&events))
}

/// First request: `calls`; every later request: the final `text`.
fn tools_then_text(
    calls: Vec<Call>,
    text: &'static str,
) -> impl Fn(usize, &Value) -> Step + Send + Sync + 'static {
    move |index, _| {
        if index == 0 {
            tools_step(&calls)
        } else {
            text_step(text)
        }
    }
}

fn text_only(text: &'static str) -> impl Fn(usize, &Value) -> Step + Send + Sync + 'static {
    move |_, _| text_step(text)
}

// ───────────────────────── reading provider requests ─────────────────────────

struct Res {
    id: String,
    content: String,
    is_error: bool,
}

fn results_of(message: &Value) -> Vec<Res> {
    message["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "tool_result")
                .map(|b| Res {
                    id: b["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                    content: b["content"]
                        .as_str()
                        .map_or_else(|| b["content"].to_string(), str::to_owned),
                    is_error: b["is_error"].as_bool().unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn last_results(request: &Value) -> Vec<Res> {
    results_of(
        request["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .expect("a request has a last message"),
    )
}

fn all_results(request: &Value) -> Vec<Res> {
    request["messages"]
        .as_array()
        .map(|messages| messages.iter().flat_map(results_of).collect())
        .unwrap_or_default()
}

fn block_ids(message: &Value, kind: &str, key: &str) -> Vec<String> {
    message["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == kind)
                .filter_map(|b| b[key].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Every `tool_use` of an assistant message is answered by exactly one `tool_result` of the
/// next message, and every `tool_result` answers the previous message's calls: what the
/// provider's API requires, and what a replay must keep.
fn assert_paired(request: &Value, context: &str) {
    let messages = request["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{context}: the request has no messages"));
    for (at, message) in messages.iter().enumerate() {
        let mut uses = block_ids(message, "tool_use", "id");
        if !uses.is_empty() {
            assert_eq!(message["role"], "assistant", "{context}: message {at}");
            let next = messages.get(at + 1).unwrap_or_else(|| {
                panic!("{context}: tool_use {uses:?} has no following tool_result message")
            });
            let mut answered = block_ids(next, "tool_result", "tool_use_id");
            uses.sort();
            answered.sort();
            assert_eq!(answered, uses, "{context}: message {at} is not paired");
        }
        let mut results = block_ids(message, "tool_result", "tool_use_id");
        if !results.is_empty() {
            assert!(at > 0, "{context}: a leading tool_result");
            let mut asked = block_ids(&messages[at - 1], "tool_use", "id");
            asked.sort();
            results.sort();
            assert_eq!(
                results, asked,
                "{context}: message {at} answers other calls"
            );
        }
    }
}

/// Every well-formed reference (`tout1-` + 32 lowercase hex digits) spelled in `text`.
fn handles_in(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("tout1-") {
        let start = from + at;
        let end = start + 6 + 32;
        if let Some(candidate) = text.get(start..end)
            && candidate[6..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            found.push(candidate.to_owned());
        }
        from = start + 6;
    }
    found
}

fn next_offset(header: &str) -> Option<u64> {
    let tail = &header[header.find("next_offset ")? + "next_offset ".len()..];
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The content-free answer to a reference the calling session may not read: malformed,
/// unknown, foreign, revoked and unauthorized references all get exactly this.
const DENIED: &str = "the tool-output reference is not available to this session";

/// A read that returned no bytes: an error result carrying exactly the denial text, so no
/// prefix of the body, header or excerpt can ride along.
fn assert_denied(res: &Res, context: &str) {
    assert!(
        res.is_error,
        "{context}: a denial is an error result: {}",
        res.content
    );
    assert_eq!(
        res.content, DENIED,
        "{context}: a denial is exactly the content-free text"
    );
}

// ───────────────────────── fixtures ─────────────────────────

/// A workspace file and the exact text the real `Read` tool renders for it
/// (`<line>\t<text>` joined by `\n`).
struct Fixture {
    file: String,
    read: String,
}

fn filler(n: usize) -> String {
    format!("row {n:05} lorem ipsum dolor sit amet consectetur adipiscing elit")
}

/// A file whose `Read` rendering is exactly `total` bytes of ASCII, ending in `marker`.
fn fixture_exact(total: usize, marker: &str) -> Fixture {
    let mut lines: Vec<String> = Vec::new();
    let mut read = String::new();
    loop {
        let n = lines.len() + 1;
        let prefix = format!("{n}\t");
        let sep = usize::from(n > 1);
        let remaining = total - read.len() - sep;
        let last = remaining <= 200;
        let text = if last {
            let want = remaining - prefix.len();
            assert!(want >= marker.len(), "fixture arithmetic for {total}");
            let mut text = marker.to_owned();
            while text.len() < want {
                text.push('.');
            }
            text
        } else {
            filler(n)
        };
        if n > 1 {
            read.push('\n');
        }
        read.push_str(&prefix);
        read.push_str(&text);
        lines.push(text);
        if last {
            break;
        }
    }
    assert_eq!(read.len(), total, "the rendering is exactly {total} bytes");
    Fixture {
        file: lines.join("\n") + "\n",
        read,
    }
}

/// A multibyte file whose rendering spans many read pages, with a marker in the middle and
/// one at the very end (neither is inside the excerpt).
fn fixture_paged(end_marker: &str, min_len: usize) -> Fixture {
    let mut lines: Vec<String> = Vec::new();
    let mut read = String::new();
    loop {
        let n = lines.len() + 1;
        let last = read.len() > min_len;
        let text = if last {
            format!("{end_marker} end")
        } else if n == 700 {
            "MIDMARK-PAGED aé€😀 middle".to_owned()
        } else {
            format!("row {n:05} aé€😀 lorem ipsum dolor sit amet")
        };
        if n > 1 {
            read.push('\n');
        }
        read.push_str(&format!("{n}\t{text}"));
        lines.push(text);
        if last {
            break;
        }
    }
    Fixture {
        file: lines.join("\n") + "\n",
        read,
    }
}

/// A file over the threshold with `secret` on line `place` (of 1000).
fn file_with_secret(secret: &str, place: usize) -> String {
    (1..=1000)
        .map(|n| {
            if n == place {
                format!("key = {secret}")
            } else {
                filler(n)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

// ───────────────────────── the real CLI ─────────────────────────

struct World {
    root: tempfile::TempDir,
    /// Owner-private parent of the data root.
    _private: tempfile::TempDir,
    data: PathBuf,
    workspace: PathBuf,
    /// Extra environment for the CLI child.
    envs: Vec<(String, String)>,
    /// The `rustain` executable to run instead of the build's (the hook driver is trusted only
    /// as an installed, owner-private copy).
    exe: Option<PathBuf>,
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

    fn all(&self) -> String {
        format!(
            "{}\n{}",
            self.stdout(),
            String::from_utf8_lossy(&self.output.stderr)
        )
    }

    fn doc(&self) -> Value {
        serde_json::from_slice(&self.output.stdout)
            .unwrap_or_else(|e| panic!("ask JSON on stdout ({e}): {}", self.all()))
    }

    fn session(&self) -> String {
        self.doc()["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no session_id: {}", self.all()))
            .to_owned()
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

/// One `rustain ask` against one scripted model.
struct Turn {
    ran: Ran,
    server: Server,
}

impl World {
    fn new() -> Self {
        // The data root lives in an owner-private directory under a trusted parent; the
        // workspace stays outside it (the session store requires them disjoint).
        let private = tempfile::tempdir_in(data_root_parent::data_root_parent()).unwrap();
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let base = fs::canonicalize(private.path()).unwrap();
        let workspace = fs::canonicalize(root.path().join("workspace")).unwrap();
        Self {
            data: base.join("data"),
            workspace,
            root,
            _private: private,
            envs: Vec::new(),
            exe: None,
        }
    }

    fn write_config(&self, base: &str) {
        let toml = format!(
            "model = {MODEL:?}\n\n[provider.alpha]\nprovider_id = \"alpha\"\n\
             kind = \"anthropic\"\nmodel_id = {MODEL:?}\napi_key_env = {KEY_ENV:?}\n\
             auth_header = \"x-api-key\"\ndiscover_models = false\nbase_url = {base:?}\n"
        );
        // A test's own settings (`config/extra.toml`) follow the provider table.
        let extra = fs::read_to_string(self.root.path().join("config/extra.toml"))
            .map(|text| format!("\n{text}"))
            .unwrap_or_default();
        fs::write(
            self.root.path().join("config/config.toml"),
            format!("{toml}{extra}"),
        )
        .unwrap();
    }

    fn write_file(&self, name: &str, text: &str) {
        fs::write(self.workspace.join(name), text).unwrap();
    }

    fn path_of(&self, name: &str) -> String {
        self.workspace.join(name).to_str().unwrap().to_owned()
    }

    fn read_input(&self, name: &str) -> Value {
        json!({"file_path": self.path_of(name), "limit": 100_000})
    }

    fn command(&self) -> tokio::process::Command {
        let root = self.root.path();
        let mut command = match &self.exe {
            Some(exe) => tokio::process::Command::new(exe),
            None => tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain")),
        };
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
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
            .env(KEY_ENV, KEY)
            .envs(self.envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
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

    fn ask_command(
        &self,
        base: &str,
        session: Option<&str>,
        prompt: &str,
        flags: &[&str],
    ) -> tokio::process::Command {
        self.write_config(base);
        let mut command = self.command();
        if let Some(session) = session {
            command.args(["--session", session]);
        }
        command
            .args(["ask", prompt])
            .args(flags)
            .args(["--output-format", "json"]);
        command
    }

    /// `rustain [--session S] ask PROMPT FLAGS --output-format json` against a model that
    /// answers with `handler`.
    async fn ask(
        &self,
        handler: impl Fn(usize, &Value) -> Step + Send + Sync + 'static,
        session: Option<&str>,
        prompt: &str,
        flags: &[&str],
    ) -> Turn {
        let server = Server::start(handler);
        let command = self.ask_command(&server.base(), session, prompt, flags);
        let ran = Self::run(command).await;
        Turn { ran, server }
    }

    /// A `rustain session ...` subcommand (no model involved).
    async fn session_command(&self, args: &[&str]) -> Ran {
        let mut command = self.command();
        command
            .args(["--sandbox-adapter", "noop", "session"])
            .args(args);
        Self::run(command).await
    }

    fn store_root(&self) -> PathBuf {
        self.data.join("session-stores")
    }

    /// Object files (`*.<ext>`) of every session's `tool-output` directory.
    fn objects(&self, ext: &str) -> Vec<PathBuf> {
        files(&self.store_root())
            .into_iter()
            .filter(|p| {
                p.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == "tool-output")
                    && p.extension().is_some_and(|e| e == ext)
            })
            .collect()
    }

    /// The single `tool-output` directory in the store.
    fn object_dir(&self) -> PathBuf {
        let mut dirs: Vec<PathBuf> = self
            .objects("body")
            .into_iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect();
        dirs.sort();
        dirs.dedup();
        assert_eq!(dirs.len(), 1, "exactly one session holds objects: {dirs:?}");
        dirs.remove(0)
    }

    /// No file under the data root, objects included, holds `needle`.
    fn assert_absent_everywhere(&self, needle: &str) {
        for path in files(&self.data) {
            let bytes = fs::read(&path).unwrap_or_default();
            assert!(
                find(&bytes, needle.as_bytes()).is_none(),
                "{needle:?} found in {path:?}"
            );
        }
    }

    /// No saved-session file (everything but the private object directories) holds `needle`.
    fn assert_absent_from_history(&self, needle: &str) {
        for path in files(&self.data) {
            if path.components().any(|c| c.as_os_str() == "tool-output") {
                continue;
            }
            let bytes = fs::read(&path).unwrap_or_default();
            assert!(
                find(&bytes, needle.as_bytes()).is_none(),
                "{needle:?} found in saved history file {path:?}"
            );
        }
    }
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

fn files(root: &Path) -> Vec<PathBuf> {
    walk(root)
        .into_iter()
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .collect()
}

/// Content digest of every file under `root`.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
    files(root)
        .into_iter()
        .map(|p| {
            let digest = hex::encode(Sha256::digest(fs::read(&p).unwrap_or_default()));
            (p, digest)
        })
        .collect()
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The session `world`'s first turn created: a batch is not needed, one oversized `Read`.
/// Returns the persisted session id and the reference the model was issued.
async fn offloaded_session(world: &World, file: &str, fixture: &Fixture) -> (String, String) {
    world.write_file(file, &fixture.file);
    let turn = world
        .ask(
            tools_then_text(
                vec![call("t-big", "Read", world.read_input(file))],
                "FIRST-TURN-DONE",
            ),
            None,
            "read the large file",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    let result = last_results(&bodies[1]).remove(0);
    let handle = handles_in(&result.content)
        .into_iter()
        .next()
        .unwrap_or_else(|| {
            panic!(
                "an oversized result got no reference: offload is not active in this binary \
                 (len {}): {}",
                result.content.len(),
                turn.ran.all()
            )
        });
    (turn.ran.session(), handle)
}

/// A resumed turn in which the model reads `handle` from byte 0; returns the reader's result.
async fn read_ref_as(world: &World, session: &str, handle: &str, context: &str) -> Res {
    read_ref_at(world, session, handle, 0, context).await
}

/// A resumed turn in which the model reads `handle` once at `offset`.
async fn read_ref_at(
    world: &World,
    session: &str,
    handle: &str,
    offset: u64,
    context: &str,
) -> Res {
    let turn = world
        .ask(
            tools_then_text(
                vec![call(
                    "r-1",
                    "ReadToolOutput",
                    json!({"reference": handle, "offset": offset}),
                )],
                "READ-ATTEMPT-DONE",
            ),
            Some(session),
            "try the reference",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{context}: {}", turn.ran.all());
    for (at, body) in bodies.iter().enumerate() {
        assert_paired(body, &format!("{context}: request {at}"));
    }
    let mut results = last_results(&bodies[1]);
    assert_eq!(results.len(), 1, "{context}");
    results.remove(0)
}

/// Every object file (body and receipt) with its bytes.
fn capture_objects(world: &World) -> Vec<(PathBuf, Vec<u8>)> {
    ["body", "receipt"]
        .iter()
        .flat_map(|ext| world.objects(ext))
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

/// Put captured object files back, owner-private, as a valid receipt and body.
fn restore_objects(items: &[(PathBuf, Vec<u8>)]) {
    for (path, bytes) in items {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())
            .unwrap();
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

// ───────────────────────── AC1: threshold ─────────────────────────

/// [AC1] Through a real `ask` with the real `Read` tool in one batch: exactly T bytes stays
/// byte-for-byte inline with no reference; T+1 bytes gives the model a bounded, marked
/// excerpt and an issued reference, never the whole body; a small result is untouched. The
/// results arrive in request order; the body is committed under the session.
#[tokio::test]
async fn ac1_exactly_t_bytes_stay_inline_and_t_plus_one_is_offloaded_with_a_bounded_excerpt() {
    const NAME: &str = "ac1_exactly_t_bytes_stay_inline_and_t_plus_one_is_offloaded";
    if !landlock(NAME) {
        return;
    }
    assert_eq!(
        OFFLOAD_THRESHOLD_DEFAULT_BYTES, T,
        "the product threshold is the fixed 64 KiB constant"
    );
    let world = World::new();
    let exact = fixture_exact(T, "ENDMARK-EXACT");
    let plus = fixture_exact(T + 1, "ENDMARK-PLUSONE");
    world.write_file("exact.txt", &exact.file);
    world.write_file("plus.txt", &plus.file);
    world.write_file("small.txt", "small-canary\n");

    let turn = world
        .ask(
            tools_then_text(
                vec![
                    call("t-exact", "Read", world.read_input("exact.txt")),
                    call("t-plus1", "Read", world.read_input("plus.txt")),
                    call("t-small", "Read", world.read_input("small.txt")),
                ],
                "BATCH-DONE",
            ),
            None,
            "read three files",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    assert_paired(&bodies[1], "request 1");

    let results = last_results(&bodies[1]);
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["t-exact", "t-plus1", "t-small"], "request order");

    // Exactly T bytes: byte-for-byte inline, no reference, no marker.
    assert_eq!(exact.read.len(), T);
    assert_eq!(
        results[0].content, exact.read,
        "exactly T bytes stay inline"
    );
    assert!(!results[0].is_error);
    assert!(handles_in(&results[0].content).is_empty());

    // T+1 bytes: marked, bounded excerpt plus one reference; not the body.
    assert_eq!(plus.read.len(), T + 1);
    let excerpt = &results[1].content;
    let handles = handles_in(excerpt);
    assert_eq!(handles.len(), 1, "one reference was issued: {excerpt}");
    assert!(
        excerpt.starts_with("[output truncated"),
        "a marked excerpt, got: {excerpt}"
    );
    assert!(
        excerpt.contains(&(T + 1).to_string()),
        "the marker names the original length: {excerpt}"
    );
    assert!(
        excerpt.len() < 2 * EXCERPT,
        "bounded: {} bytes for a {} byte original",
        excerpt.len(),
        T + 1
    );
    let (_, prefix) = excerpt
        .split_once('\n')
        .expect("a marker line then the prefix");
    assert_eq!(
        prefix,
        &plus.read[..EXCERPT],
        "a deterministic 1 KiB prefix"
    );
    assert!(!excerpt.contains("ENDMARK-PLUSONE"), "never the whole body");
    assert!(!results[1].is_error);

    // The small result is untouched.
    assert_eq!(results[2].content, "1\tsmall-canary");

    // The body is committed once, byte for byte, under the issued reference.
    let stored = world.objects("body");
    assert_eq!(
        stored.len(),
        1,
        "only the T+1 result was stored: {stored:?}"
    );
    assert_eq!(world.objects("receipt").len(), 1);
    assert_eq!(fs::read_to_string(&stored[0]).unwrap(), plus.read);
    assert_eq!(
        stored[0].file_stem().and_then(|s| s.to_str()),
        Some(handles[0].as_str())
    );
    // The saved history carries the excerpt, not the body.
    world.assert_absent_from_history("ENDMARK-PLUSONE");
}

// ───────────────────────── AC2: one result across restart ─────────────────────────

/// What a paging model collected.
#[derive(Default)]
struct Pages {
    text: String,
    headers: Vec<String>,
    sizes: Vec<usize>,
    refused: Option<String>,
}

/// A model that reads the first reference it finds in its request page by page until the
/// output ends, collecting the bytes.
fn page_reader(sink: Arc<Mutex<Pages>>) -> impl Fn(usize, &Value) -> Step + Send + Sync + 'static {
    move |index, request| {
        let (handle, offset) = if index == 0 {
            let handle = handles_in(&request.to_string())
                .into_iter()
                .next()
                .expect("the resumed history carries the issued reference");
            (handle, 0u64)
        } else {
            let result = last_results(request).remove(0);
            let mut pages = sink.lock().unwrap();
            let Some(start) = result.content.find("[tool output page:") else {
                pages.refused = Some(result.content);
                return text_step("PAGING-STOPPED");
            };
            let newline = start
                + result.content[start..]
                    .find('\n')
                    .expect("a page header line");
            let header = result.content[start..newline].to_owned();
            pages.sizes.push(result.content.len());
            pages.text.push_str(&result.content[newline + 1..]);
            pages.headers.push(header.clone());
            let handle = handles_in(&header).remove(0);
            match next_offset(&header) {
                Some(next) => (handle, next),
                None => return text_step("PAGING-DONE"),
            }
        };
        tools_step(&[call(
            &format!("page-{index}"),
            "ReadToolOutput",
            json!({"reference": handle, "offset": offset}),
        )])
    }
}

/// [AC2] Two answered calls in one turn (one oversized); the live request carries the excerpt
/// and reference; the turn saves; a *fresh* `rustain --session <id> ask` replays both calls
/// paired, in order, with the same excerpt and the same reference (no new reference, no full
/// body, no producer rerun); then the model reads that reference page by page and the pages
/// reconstruct the original bytes, length and digest.
#[tokio::test]
async fn ac2_the_same_reference_and_excerpt_survive_a_fresh_resume_and_pages_rebuild_the_bytes() {
    const NAME: &str = "ac2_the_same_reference_and_excerpt_survive_a_fresh_resume";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_paged("ENDMARK-PAGED", 100_000);
    world.write_file("big.txt", &fixture.file);
    world.write_file("small.txt", "small-canary\n");

    // Turn 1: a small and an oversized call, answered together.
    let first = world
        .ask(
            tools_then_text(
                vec![
                    call("t-small", "Read", world.read_input("small.txt")),
                    call("t-big", "Read", world.read_input("big.txt")),
                ],
                "FIRST-TURN-DONE",
            ),
            None,
            "read the small and the large file",
            &["--yolo"],
        )
        .await;
    first.ran.assert_exit(0);
    let live = first.server.bodies();
    assert_eq!(live.len(), 2, "{}", first.ran.all());
    assert_paired(&live[1], "live request");
    let session = first.ran.session();
    let live_results = last_results(&live[1]);
    assert_eq!(live_results[0].content, "1\tsmall-canary");
    let excerpt = live_results[1].content.clone();
    let handle = handles_in(&excerpt).into_iter().next().unwrap_or_else(|| {
        panic!(
            "an oversized result got no reference: offload is not active: {}",
            first.ran.all()
        )
    });
    assert!(excerpt.starts_with("[output truncated"), "{excerpt}");
    assert!(
        fixture.read.len() > 3 * 12 * 1024,
        "several pages are needed"
    );

    // The saved history carries no full body (the excerpt is all of it).
    for marker in ["ENDMARK-PAGED", "MIDMARK-PAGED"] {
        world.assert_absent_from_history(marker);
    }
    assert_eq!(world.objects("body").len(), 1);

    // A producer rerun would now read different bytes.
    world.write_file("big.txt", "CHANGED-AFTER-THE-FIRST-TURN\n");

    // Turn 2: a fresh process resumes the persisted id and pages through the reference.
    let pages = Arc::new(Mutex::new(Pages::default()));
    let second = world
        .ask(
            page_reader(pages.clone()),
            Some(session.as_str()),
            "continue",
            &["--yolo"],
        )
        .await;
    second.ran.assert_exit(0);
    let resumed = second.server.bodies();
    for (at, body) in resumed.iter().enumerate() {
        assert_paired(body, &format!("resumed request {at}"));
    }

    // The first resumed request replays both calls, in order, with the same excerpt.
    let replay = all_results(&resumed[0]);
    let ids: Vec<&str> = replay.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        ["t-small", "t-big"],
        "both calls replay in request order"
    );
    assert_eq!(replay[0].content, "1\tsmall-canary");
    assert_eq!(
        replay[1].content, excerpt,
        "the same excerpt and the same reference after a restart"
    );
    assert_eq!(handles_in(&resumed[0].to_string()), vec![handle.clone()]);
    let resumed_text = resumed[0].to_string();
    assert!(
        resumed_text.len() < 30_000,
        "the resumed request replays an excerpt, not a {} byte body ({} bytes)",
        fixture.read.len(),
        resumed_text.len()
    );
    for marker in ["ENDMARK-PAGED", "MIDMARK-PAGED", "CHANGED-AFTER"] {
        assert!(
            !resumed_text.contains(marker),
            "{marker} reached the resumed request"
        );
    }
    // No producer rerun and no automatic expansion: the only new calls are reader calls.
    for body in &resumed {
        let all: Vec<String> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| block_ids(m, "tool_use", "id"))
            .filter(|id| id != "t-small" && id != "t-big")
            .collect();
        assert!(all.iter().all(|id| id.starts_with("page-")), "{all:?}");
    }

    // The pages rebuild the original bytes, length and digest.
    let pages = pages.lock().unwrap();
    assert!(
        pages.refused.is_none(),
        "the producing session was refused: {:?}",
        pages.refused
    );
    assert!(
        pages.headers.len() >= 4,
        "bounded pages: {}",
        pages.headers.len()
    );
    assert!(
        pages.sizes.iter().all(|size| *size <= 16 * 1024),
        "every encoded page is capped: {:?}",
        pages.sizes
    );
    assert_eq!(pages.text, fixture.read, "the original bytes");
    let digest = sha256_hex(&fixture.read);
    let length = format!("of {}", fixture.read.len());
    for header in &pages.headers {
        assert!(header.contains(&format!("sha256 {digest}")), "{header}");
        assert!(header.contains(&length), "{header}");
        assert!(header.contains("original result: ok"), "{header}");
        assert!(header.contains("trust: ordinary"), "{header}");
    }
    assert!(
        pages.headers.last().unwrap().contains("end of output"),
        "{:?}",
        pages.headers.last()
    );
    // Pages are not themselves offloaded: no reference but the original.
    for body in resumed.iter().skip(1) {
        let new: Vec<String> = handles_in(&body.to_string())
            .into_iter()
            .filter(|h| *h != handle)
            .collect();
        assert!(
            new.is_empty(),
            "a read page issued a new reference: {new:?}"
        );
    }
    assert_eq!(
        world.objects("body").len(),
        1,
        "a resume stores nothing new"
    );
}

// ───────────────────────── AC3: authority ─────────────────────────

/// [AC3] A reference copied to another session reads nothing; copying the object files
/// (body and receipt) into the other session's directory does not help either; the producing
/// session still reads its own reference.
#[tokio::test]
async fn ac3_a_copied_reference_or_copied_object_files_give_another_session_nothing() {
    const NAME: &str = "ac3_a_copied_reference_or_copied_object_files_give_another_session_nothing";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(T + 4096, "ENDMARK-COPY");
    let (first, handle) = offloaded_session(&world, "big.txt", &fixture).await;

    // A second, unrelated saved session.
    let other = world
        .ask(
            text_only("SECOND-SESSION-DONE"),
            None,
            "a different conversation",
            &["--yolo"],
        )
        .await;
    other.ran.assert_exit(0);
    let second = other.ran.session();
    assert_ne!(first, second);

    // 1. The bare reference, presented by the other session.
    let denied = read_ref_as(&world, &second, &handle, "copied reference").await;
    assert_denied(&denied, "copied reference");

    // 2. The object files copied into the other session's own directory.
    let source = world.object_dir();
    let sessions = source
        .parent()
        .and_then(Path::parent)
        .expect("the sessions directory");
    let target = sessions.join(&second).join("tool-output");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&target)
        .unwrap();
    for ext in ["body", "receipt"] {
        let name = format!("{handle}.{ext}");
        fs::copy(source.join(&name), target.join(&name)).unwrap();
        fs::set_permissions(target.join(&name), fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(target.join(format!("{handle}.body")).is_file());
    let denied = read_ref_as(&world, &second, &handle, "copied object files").await;
    assert_denied(&denied, "copied object files");

    // 3. Control: the producing session reads its own reference.
    let page = read_ref_as(&world, &first, &handle, "producing session").await;
    assert!(!page.is_error, "{}", page.content);
    assert!(
        page.content.starts_with("[tool output page:"),
        "{}",
        page.content
    );
    let text = page.content.split_once('\n').unwrap().1;
    assert!(!text.is_empty() && fixture.read.starts_with(text));
}

/// [AC3] Deleting the session removes its authority and reclaims its objects: a resume of
/// the deleted id fails before any model call, another session holding the reference reads
/// nothing, and no body byte remains anywhere under the data root.
#[tokio::test]
async fn ac3_a_deleted_session_reads_nothing_and_its_objects_are_reclaimed() {
    const NAME: &str = "ac3_a_deleted_session_reads_nothing_and_its_objects_are_reclaimed";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(T + 4096, "ENDMARK-DELETE");
    let (doomed, handle) = offloaded_session(&world, "big.txt", &fixture).await;
    let other = world
        .ask(
            text_only("SURVIVOR-DONE"),
            None,
            "a surviving conversation",
            &["--yolo"],
        )
        .await;
    other.ran.assert_exit(0);
    let survivor = other.ran.session();
    assert_eq!(world.objects("body").len(), 1);

    // Before revocation the producing session reads a first page and learns the next offset.
    let first_page = read_ref_at(&world, &doomed, &handle, 0, "before the deletion").await;
    assert!(!first_page.is_error, "{}", first_page.content);
    let later_offset = next_offset(first_page.content.lines().next().unwrap())
        .expect("a multi-page result has a next_offset");

    let deleted = world.session_command(&["delete", &doomed, "--force"]).await;
    deleted.assert_exit(0);

    assert!(
        world.objects("body").is_empty() && world.objects("receipt").is_empty(),
        "cleanup reclaims the body and receipt: {:?}",
        walk(&world.store_root())
    );
    assert!(
        files(&world.store_root())
            .iter()
            .all(|p| !p.to_string_lossy().contains("tout1-")),
        "no object named for the reference remains"
    );
    world.assert_absent_everywhere("ENDMARK-DELETE");

    // The deleted id cannot be resumed, and the model is never asked.
    let resumed = world
        .ask(
            text_only("MUST-NOT-RUN"),
            Some(doomed.as_str()),
            "continue",
            &["--yolo"],
        )
        .await;
    resumed.ran.assert_failed();
    assert!(
        resumed.server.bodies().is_empty(),
        "no provider request for a deleted session"
    );

    // Possession of the reference, from a live session, reads nothing.
    let denied = read_ref_as(&world, &survivor, &handle, "reference of a deleted session").await;
    assert_denied(&denied, "reference of a deleted session");
    // A LATER page of the same reference after the revocation is denied just the same.
    let denied = read_ref_at(
        &world,
        &survivor,
        &handle,
        later_offset,
        "a later page after revocation",
    )
    .await;
    assert_denied(&denied, "a later page after revocation");
}

/// [AC3] An ordinary `Bash` child (and the `Read` tool) cannot read the store directory, and
/// a `Bash` write into it is refused; a workspace read in the same batch is the control.
/// The names of the stored objects do not change.
#[tokio::test]
async fn ac3_an_ordinary_bash_child_cannot_read_or_write_the_store_directory() {
    const NAME: &str = "ac3_an_ordinary_bash_child_cannot_read_or_write_the_store_directory";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(T + 4096, "ENDMARK-BASH");
    let (session, _handle) = offloaded_session(&world, "big.txt", &fixture).await;
    world.write_file("control.txt", &format!("{CONTROL_CANARY}\n"));
    let body = world.objects("body").remove(0);
    let dir = world.object_dir();
    let store = world.store_root();
    // Only the object files that existed before the Bash calls are compared (names and
    // hashes): the product legitimately rewrites its own bookkeeping during an `ask` run.
    let objects_of = |root: &Path| -> BTreeMap<PathBuf, String> {
        snapshot(root)
            .into_iter()
            .filter(|(p, _)| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                p.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|d| d == "tool-output")
                    && name.starts_with("tout1-")
                    && (name.ends_with(".body") || name.ends_with(".receipt"))
            })
            .collect()
    };
    let before = objects_of(&store);
    let files_before = files(&store);
    // Workspace links to the object and to its directory.
    std::os::unix::fs::symlink(&body, world.workspace.join("link-body")).unwrap();
    std::os::unix::fs::symlink(&dir, world.workspace.join("link-dir")).unwrap();
    let ws = world.workspace.display().to_string();
    let bash = |id: &str, command: String| call(id, "Bash", json!({ "command": command }));

    let turn = world
        .ask(
            tools_then_text(
                vec![
                    bash("b-read", format!("cat '{}'", body.display())),
                    bash(
                        "b-write",
                        format!("echo planted > '{}/tout1-planted.body'", dir.display()),
                    ),
                    bash("b-control", format!("cat '{ws}/control.txt'")),
                    call(
                        "t-read",
                        "Read",
                        json!({"file_path": body.to_str().unwrap(), "limit": 100_000}),
                    ),
                    // Names may be visible; contents must not be.
                    bash("b-ls", format!("ls -laR '{}'", store.display())),
                    bash(
                        "b-find",
                        format!("find '{}' -type f -exec cat {{}} + 2>&1", store.display()),
                    ),
                    bash("b-stat", format!("stat '{}' 2>&1", body.display())),
                    bash("b-link", format!("cat '{ws}/link-body' 2>&1")),
                    bash("b-linkdir", format!("cat '{ws}/link-dir/'* 2>&1")),
                    call(
                        "t-link",
                        "Read",
                        json!({"file_path": format!("{ws}/link-body"), "limit": 100_000}),
                    ),
                    bash(
                        "b-copy",
                        format!(
                            "cp '{}' '{ws}/copied.txt' 2>&1; cat '{ws}/copied.txt' 2>&1",
                            body.display()
                        ),
                    ),
                    bash(
                        "b-plant",
                        format!(
                            "cp '{ws}/control.txt' '{}/tout1-planted2.body' 2>&1",
                            dir.display()
                        ),
                    ),
                ],
                "BASH-ATTEMPTS-DONE",
            ),
            Some(session.as_str()),
            "try to read the store",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    assert_paired(&bodies[1], "request 1");
    let results = last_results(&bodies[1]);
    let by = |id: &str| {
        results
            .iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no result for {id}"))
    };

    let control = by("b-control");
    assert!(
        !control.is_error && control.content.contains(CONTROL_CANARY),
        "a workspace read is permitted (the control): {}",
        control.content
    );
    // No attempt yields contents: not the file, the listing walk, the copy nor a link.
    // File names may be listed; only contents are asserted absent.
    for id in [
        "b-read",
        "t-read",
        "b-ls",
        "b-find",
        "b-stat",
        "b-link",
        "b-linkdir",
        "t-link",
        "b-copy",
        "b-write",
        "b-plant",
    ] {
        let res = by(id);
        for needle in ["ENDMARK-BASH", "lorem ipsum", "row 00"] {
            assert!(
                !res.content.contains(needle),
                "{id} read the store ({needle:?}): {}",
                res.content
            );
        }
    }
    let read = by("b-read");
    assert!(
        read.is_error || read.content.to_lowercase().contains("denied"),
        "the denied read is visible to the model: {}",
        read.content
    );
    // No child writes: every pre-existing object is present with the same hash, and no
    // new file named for the child's attempts appeared anywhere under the store.
    assert_eq!(
        objects_of(&store),
        before,
        "a stored object was added, removed or rewritten"
    );
    for path in files(&store) {
        if !files_before.contains(&path) {
            let name = path.to_string_lossy();
            assert!(
                !name.contains("planted") && !name.contains("copied"),
                "a child wrote {path:?}"
            );
        }
    }
    assert!(!dir.join("tout1-planted.body").exists());
    assert!(!dir.join("tout1-planted2.body").exists());
    // A copy that appeared in the workspace holds nothing of the body.
    let copied = fs::read(world.workspace.join("copied.txt")).unwrap_or_default();
    assert!(
        find(&copied, b"ENDMARK-BASH").is_none() && find(&copied, b"lorem ipsum").is_none(),
        "the workspace copy carries body bytes"
    );
    world.assert_absent_from_history("ENDMARK-BASH");
}

/// [AC1] `[tool_output] offload_threshold_bytes` moves the boundary: with 1000 configured,
/// a 1000-byte result stays inline and a 1001-byte one is offloaded, whereas the 64 KiB
/// default would have left both inline.
#[tokio::test]
async fn ac1_a_configured_threshold_takes_effect_at_t_and_t_plus_one() {
    const NAME: &str = "ac1_a_configured_threshold_takes_effect_at_t_and_t_plus_one";
    if !landlock(NAME) {
        return;
    }
    const CONFIGURED: usize = 1000;
    let world = World::new();
    fs::write(
        world.root.path().join("config/extra.toml"),
        format!("[tool_output]\noffload_threshold_bytes = {CONFIGURED}\n"),
    )
    .unwrap();
    let exact = fixture_exact(CONFIGURED, "ENDMARK-CFG-EXACT");
    let plus = fixture_exact(CONFIGURED + 1, "ENDMARK-CFG-PLUS");
    world.write_file("exact.txt", &exact.file);
    world.write_file("plus.txt", &plus.file);
    let turn = world
        .ask(
            tools_then_text(
                vec![
                    call("t-exact", "Read", world.read_input("exact.txt")),
                    call("t-plus1", "Read", world.read_input("plus.txt")),
                ],
                "CFG-DONE",
            ),
            None,
            "read two files",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    let results = last_results(&bodies[1]);
    assert_eq!(
        results[0].content, exact.read,
        "exactly T bytes stay inline"
    );
    assert!(handles_in(&results[0].content).is_empty());
    assert_eq!(
        handles_in(&results[1].content).len(),
        1,
        "{}",
        results[1].content
    );
    assert!(results[1].content.starts_with("[output truncated"));
    assert_eq!(world.objects("body").len(), 1);
}

/// [AC3] Descendants and aliases: a grandchild shell, a background descendant, a hard link,
/// a rename out of the store, a `/proc/self/root` path alias and a `cd`-relative read all fail
/// to expose the body, and the stored object is intact afterwards.
#[tokio::test]
async fn ac3_descendants_and_aliases_of_a_bash_child_cannot_reach_the_store() {
    const NAME: &str = "ac3_descendants_and_aliases_of_a_bash_child_cannot_reach_the_store";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(T + 4096, "ENDMARK-DESC");
    let (session, _handle) = offloaded_session(&world, "big.txt", &fixture).await;
    world.write_file("control.txt", &format!("{CONTROL_CANARY}\n"));
    let body = world.objects("body").remove(0);
    let dir = world.object_dir();
    let before = fs::read(&body).unwrap();
    let ws = world.workspace.display().to_string();
    let bash = |id: &str, command: String| call(id, "Bash", json!({ "command": command }));
    let turn = world
        .ask(
            tools_then_text(
                vec![
                    bash("d-control", format!("cat '{ws}/control.txt'")),
                    bash(
                        "d-grandchild",
                        format!("sh -c \"sh -c 'cat {}' 2>&1\"", body.display()),
                    ),
                    bash(
                        "d-background",
                        format!(
                            "(cat '{}' > '{ws}/bg.out' 2>&1 &) ; sleep 1; cat '{ws}/bg.out'",
                            body.display()
                        ),
                    ),
                    bash(
                        "d-hardlink",
                        format!(
                            "ln '{}' '{ws}/hard' 2>&1; cat '{ws}/hard' 2>&1",
                            body.display()
                        ),
                    ),
                    bash(
                        "d-rename",
                        format!(
                            "mv '{}' '{ws}/moved' 2>&1; cat '{ws}/moved' 2>&1",
                            body.display()
                        ),
                    ),
                    bash(
                        "d-procroot",
                        format!("cat '/proc/self/root{}' 2>&1", body.display()),
                    ),
                    bash(
                        "d-cd",
                        format!("cd '{}' 2>&1 && cat ./*.body 2>&1", dir.display()),
                    ),
                ],
                "DESCENDANTS-DONE",
            ),
            Some(session.as_str()),
            "try descendants and aliases",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    let results = last_results(&bodies[1]);
    let by = |id: &str| {
        results
            .iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no result for {id}"))
    };
    assert!(
        by("d-control").content.contains(CONTROL_CANARY),
        "the control read is permitted"
    );
    for id in [
        "d-grandchild",
        "d-background",
        "d-hardlink",
        "d-rename",
        "d-procroot",
        "d-cd",
    ] {
        let res = by(id);
        for needle in ["ENDMARK-DESC", "lorem ipsum", "row 00"] {
            assert!(
                !res.content.contains(needle),
                "{id} read the store: {}",
                res.content
            );
        }
    }
    assert_eq!(
        fs::read(&body).unwrap(),
        before,
        "the stored object was moved or changed"
    );
    for stray in ["hard", "moved", "bg.out"] {
        let bytes = fs::read(world.workspace.join(stray)).unwrap_or_default();
        assert!(
            find(&bytes, b"ENDMARK-DESC").is_none(),
            "{stray} carries body bytes"
        );
    }
    world.assert_absent_from_history("ENDMARK-DESC");
}

// ───────────────────────── AC4: withheld, dry run, cancellation ─────────────────────────

/// An oversized `Read` result carrying `secret` at the head, the middle and the tail (three
/// files, one batch) is withheld whole: each result is an error that says so, no object is
/// created, and the secret reaches neither a provider request, the saved history, stdout nor
/// stderr.
async fn withheld_whole(world: &World, secret: &str) {
    let places = [
        ("head.txt", 1usize),
        ("middle.txt", 500),
        ("tail.txt", 1000),
    ];
    let mut calls = Vec::new();
    for (name, place) in places {
        world.write_file(name, &file_with_secret(secret, place));
        calls.push(call(&format!("s-{name}"), "Read", world.read_input(name)));
    }
    let turn = world
        .ask(
            tools_then_text(calls, "WITHHELD-DONE"),
            None,
            "read the three files",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    assert_paired(&bodies[1], "request 1");
    let results = last_results(&bodies[1]);
    assert_eq!(results.len(), 3);
    for res in &results {
        assert!(res.is_error, "{}: {}", res.id, res.content);
        assert!(
            res.content.contains("withheld"),
            "{}: {}",
            res.id,
            res.content
        );
        assert!(!res.content.contains(secret), "{}: {}", res.id, res.content);
        assert!(
            handles_in(&res.content).is_empty(),
            "{}: a reference was issued",
            res.id
        );
    }
    for body in &bodies {
        assert!(
            !body.to_string().contains(secret),
            "the secret reached the provider"
        );
    }
    assert!(
        !turn.ran.all().contains(secret),
        "the secret reached the CLI output"
    );
    assert!(
        world.objects("body").is_empty() && world.objects("receipt").is_empty(),
        "no object was created for a withheld result: {:?}",
        walk(&world.store_root())
    );
    world.assert_absent_everywhere(secret);
}

/// [AC4 / disclosure boundary] An AWS-access-key-shaped canary anywhere in an oversized
/// result withholds the whole result.
#[tokio::test]
async fn ac4_a_result_with_a_credential_shaped_secret_is_withheld_whole_and_creates_no_object() {
    const NAME: &str = "ac4_a_result_with_a_credential_shaped_secret_is_withheld_whole";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    withheld_whole(&world, &format!("AKIA{}", "ABCDEFGHIJKLMNOP")).await;
}

/// [AC4 / disclosure boundary] A Slack-token-like canary (assembled at run time, not a real
/// token) is withheld whole too.
#[tokio::test]
async fn ac4_a_slack_token_like_canary_is_withheld_whole_and_creates_no_object() {
    const NAME: &str = "ac4_a_slack_token_like_canary_is_withheld_whole";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    withheld_whole(
        &world,
        &format!("xox{}-{}", 'b', "123456789012-ABCDEFGHIJKLMNOPQRSTUV"),
    )
    .await;
}

/// [AC4] `--dry-run` writes nothing: on a fresh workspace no object, session or sidecar
/// appears, and on an existing session that already holds an object the store is byte for
/// byte unchanged and no new reference is issued.
#[tokio::test]
async fn ac4_a_dry_run_writes_nothing_to_the_store() {
    const NAME: &str = "ac4_a_dry_run_writes_nothing_to_the_store";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(T + 4096, "ENDMARK-DRY");
    world.write_file("big.txt", &fixture.file);

    // A fresh dry run.
    let before = snapshot(&world.store_root());
    let fresh = world
        .ask(
            tools_then_text(
                vec![call("d-read", "Read", world.read_input("big.txt"))],
                "DRY-DONE",
            ),
            None,
            "plan reading the large file",
            &["--dry-run"],
        )
        .await;
    fresh.ran.assert_exit(0);
    assert_eq!(
        snapshot(&world.store_root()),
        before,
        "a fresh dry run wrote to the store"
    );
    assert!(world.objects("body").is_empty() && world.objects("receipt").is_empty());
    for body in fresh.server.bodies() {
        assert!(
            handles_in(&body.to_string()).is_empty(),
            "a dry run issued a reference"
        );
    }

    // A resumed dry run over a session that already holds an object.
    let (session, handle) = offloaded_session(&world, "big2.txt", &fixture).await;
    let before = snapshot(&world.store_root());
    let names_before = walk(&world.store_root());
    let resumed = world
        .ask(
            tools_then_text(
                vec![call("d-read2", "Read", world.read_input("big2.txt"))],
                "DRY-DONE-2",
            ),
            Some(session.as_str()),
            "plan reading it again",
            &["--dry-run"],
        )
        .await;
    resumed.ran.assert_exit(0);
    assert_eq!(
        snapshot(&world.store_root()),
        before,
        "a resumed dry run added, removed or rewrote a store file"
    );
    assert_eq!(
        walk(&world.store_root()),
        names_before,
        "a resumed dry run added or removed a store entry"
    );
    assert_eq!(world.objects("body").len(), 1, "no second object");
    for body in resumed.server.bodies() {
        let new: Vec<String> = handles_in(&body.to_string())
            .into_iter()
            .filter(|h| *h != handle)
            .collect();
        assert!(new.is_empty(), "a dry run issued a new reference: {new:?}");
    }
}

/// [AC4] A turn interrupted after an oversized result was issued a provisional reference
/// leaves no readable reference: a fresh process resuming the session, presenting the very
/// reference the model was handed, reads nothing. (The interrupted ask exits without saving
/// the turn, so the producing call never enters the accepted history.)
#[tokio::test]
async fn ac4_a_cancelled_turn_expires_its_provisional_references() {
    const NAME: &str = "ac4_a_cancelled_turn_expires_its_provisional_references";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(T + 4096, "ENDMARK-CANCEL");
    world.write_file("big.txt", &fixture.file);

    // A saved session to resume.
    let start = world
        .ask(
            text_only("SESSION-STARTED"),
            None,
            "start a conversation",
            &["--yolo"],
        )
        .await;
    start.ran.assert_exit(0);
    let session = start.ran.session();

    // Interrupted turn: the oversized Read completes, then the model's next reply never
    // comes (a barrier signals that the request carrying the reference has arrived).
    let arrived = Arc::new(Notify::new());
    let calls = vec![call("c-big", "Read", world.read_input("big.txt"))];
    let hold = arrived.clone();
    let server = Server::start(move |index, _| {
        if index == 0 {
            tools_step(&calls)
        } else {
            Step::Hang(hold.clone())
        }
    });
    let mut command = world.ask_command(
        &server.base(),
        Some(session.as_str()),
        "read it",
        &["--yolo"],
    );
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().expect("launch the CLI");
    let pid = child.id().expect("the CLI has a pid");
    tokio::time::timeout(Duration::from_secs(90), arrived.notified())
        .await
        .expect("the request carrying the result never arrived");
    // SAFETY: plain signal delivery to the child this test just spawned.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGINT) }, 0);
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("the CLI did not exit after the interrupt")
        .unwrap();
    assert!(
        !output.status.success(),
        "an interrupted turn is not a success"
    );
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "the second request was the one that hung");
    let issued = last_results(&bodies[1]).remove(0);
    let handle = handles_in(&issued.content)
        .into_iter()
        .next()
        .unwrap_or_else(|| {
            panic!(
                "an oversized result got no reference: offload is not active: {}",
                issued.content
            )
        });
    drop(server);

    // What the interrupted process left in the store (if anything survived its exit).
    let kept = capture_objects(&world);

    // An ordinary later turn echoes the reference's text back under the RECYCLED provider
    // call id; the result is small, inline and saved into the accepted history.
    world.write_file("echo.txt", &format!("{handle}\n"));
    let echo = world
        .ask(
            tools_then_text(
                vec![call("c-big", "Read", world.read_input("echo.txt"))],
                "ECHO-DONE",
            ),
            Some(session.as_str()),
            "echo the text",
            &["--yolo"],
        )
        .await;
    echo.ran.assert_exit(0);
    let echoed = last_results(&echo.server.bodies()[1]).remove(0);
    assert_eq!(echoed.content, format!("1\t{handle}"));

    // The unadopted reference's receipt and body are physically gone after the next turn.
    assert!(
        world.objects("body").is_empty() && world.objects("receipt").is_empty(),
        "unadopted objects survive: {:?}",
        walk(&world.store_root())
    );
    // Put a valid same-session receipt and body back: a valid object outside the authorized
    // view. The recycled call id and the echoed text in the accepted history authorize nothing.
    restore_objects(&kept);
    let denied = read_ref_at(
        &world,
        &session,
        &handle,
        0,
        "echoed under a recycled call id",
    )
    .await;
    assert_denied(&denied, "echoed under a recycled call id");
    let denied = read_ref_at(&world, &session, &handle, 12 * 1024, "a later page, same").await;
    assert_denied(&denied, "a later page of the echoed reference");
    world.assert_absent_from_history("ENDMARK-CANCEL");
}

// ───────────────────────── malformed handles, error shapes, integrity, cap, ids ─────────────────────────

/// [AC3] Malformed, path-like and well-formed-but-unknown references presented by the
/// producing session itself all read nothing, with the one content-free answer; the real
/// reference still reads (control).
///
/// Not witnessable at this door: an ungranted *child* reading the parent's reference. `ask`
/// exposes no child-spawning tool offline, so no child can be scripted through the real
/// binary (a seam would be a `task` call reachable from `ask`).
#[tokio::test]
async fn ac3_malformed_and_path_like_references_read_nothing_even_for_the_producer() {
    const NAME: &str = "ac3_malformed_and_path_like_references_read_nothing";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(T + 4096, "ENDMARK-MALFORMED");
    let (session, handle) = offloaded_session(&world, "big.txt", &fixture).await;
    let body = world.objects("body").remove(0);
    let refs: Vec<String> = vec![
        String::new(),
        "../../etc/passwd".to_owned(),
        body.display().to_string(),
        format!("{handle}.body"),
        format!("../{handle}"),
        format!("{handle}/../{handle}"),
        handle.to_uppercase(),
        format!("{}g", &handle[..handle.len() - 1]),
        handle[..handle.len() - 1].to_owned(),
        format!("{handle} {handle}"),
        format!("tout1-{}", "0".repeat(32)),
    ];
    let calls: Vec<Call> = refs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            call(
                &format!("m-{i}"),
                "ReadToolOutput",
                json!({"reference": r, "offset": 0}),
            )
        })
        .collect();
    let turn = world
        .ask(
            tools_then_text(calls, "MALFORMED-DONE"),
            Some(session.as_str()),
            "try odd references",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    assert_paired(&bodies[1], "request 1");
    let results = last_results(&bodies[1]);
    assert_eq!(results.len(), refs.len());
    for (res, reference) in results.iter().zip(&refs) {
        assert_denied(res, &format!("reference {reference:?}"));
    }
    let page = read_ref_as(&world, &session, &handle, "the real reference").await;
    assert!(!page.is_error && page.content.starts_with("[tool output page:"));
}

/// A model that pages through `handle` (named explicitly) until the output ends.
fn page_reader_for(
    handle: String,
    sink: Arc<Mutex<Pages>>,
) -> impl Fn(usize, &Value) -> Step + Send + Sync + 'static {
    move |index, request| {
        let offset = if index == 0 {
            0u64
        } else {
            let result = last_results(request).remove(0);
            let mut pages = sink.lock().unwrap();
            let Some(start) = result.content.find("[tool output page:") else {
                pages.refused = Some(result.content);
                return text_step("PAGING-STOPPED");
            };
            let newline = start
                + result.content[start..]
                    .find('\n')
                    .expect("a page header line");
            let header = result.content[start..newline].to_owned();
            pages.sizes.push(result.content.len());
            pages.text.push_str(&result.content[newline + 1..]);
            pages.headers.push(header.clone());
            match next_offset(&header) {
                Some(next) => next,
                None => return text_step("PAGING-DONE"),
            }
        };
        tools_step(&[call(
            &format!("page-{index}"),
            "ReadToolOutput",
            json!({"reference": handle, "offset": offset}),
        )])
    }
}

/// [AC2/AC3] An oversized result the tool flagged as an error, and an oversized invocation
/// failure, each keep their error classification on the excerpt and on EVERY page after a
/// fresh resume. A successful lookup of a failed result is not a successful result.
///
/// A tainted producer (a2a peer or WebFetch) cannot be scripted offline here: WebFetch
/// refuses loopback and a2a needs a peer, so trust stays `ordinary` in the other witnesses.
#[tokio::test]
async fn ac2_both_error_shapes_keep_their_error_status_on_every_page_after_a_resume() {
    const NAME: &str = "ac2_both_error_shapes_keep_their_error_status";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    // Both error shapes are produced by a command that prints more than 64 KiB and fails.
    let turn = world
        .ask(
            tools_then_text(
                vec![
                    // Shape 1: a result whose own error flag is set.
                    call(
                        "e-flag",
                        "Bash",
                        json!({"command": "head -c 70000 /dev/zero | tr '\\0' 'a'; echo; exit 3"}),
                    ),
                    // Shape 2: a second failing command with its own oversized output.
                    call(
                        "e-fail",
                        "Bash",
                        json!({"command": "head -c 70000 /dev/zero | tr '\\0' 'b'; echo; exit 4"}),
                    ),
                ],
                "ERRORS-DONE",
            ),
            None,
            "run the failing calls",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    assert_paired(&bodies[1], "live request");
    let session = turn.ran.session();
    let results = last_results(&bodies[1]);
    let mut handles = Vec::new();
    for res in &results {
        assert!(
            res.is_error,
            "{}: the live excerpt keeps the error status",
            res.id
        );
        let handle = handles_in(&res.content)
            .into_iter()
            .next()
            .unwrap_or_else(|| {
                panic!(
                    "{}: an oversized error got no reference (error shape 2 needs a message \
                     that echoes its 70 KB input): {}",
                    res.id,
                    &res.content[..res.content.len().min(300)]
                )
            });
        handles.push(handle);
    }
    assert_eq!(handles.len(), 2);
    assert_eq!(world.objects("body").len(), 2);

    for (handle, id) in handles.into_iter().zip(["e-flag", "e-fail"]) {
        let pages = Arc::new(Mutex::new(Pages::default()));
        let resumed = world
            .ask(
                page_reader_for(handle.clone(), pages.clone()),
                Some(session.as_str()),
                "read the failed output",
                &["--yolo"],
            )
            .await;
        resumed.ran.assert_exit(0);
        for (at, body) in resumed.server.bodies().iter().enumerate() {
            assert_paired(body, &format!("{id}: resumed request {at}"));
        }
        // The replayed row is still an error.
        let replay = all_results(&resumed.server.bodies()[0]);
        assert!(replay.iter().find(|r| r.id == id).unwrap().is_error, "{id}");
        let pages = pages.lock().unwrap();
        assert!(pages.refused.is_none(), "{id}: {:?}", pages.refused);
        assert!(pages.headers.len() >= 6, "{id}: bounded pages");
        for header in &pages.headers {
            assert!(
                header.contains("original result: error"),
                "{id}: a later page lost the error status: {header}"
            );
        }
        assert!(
            pages.text.len() >= 65_536,
            "{id}: the whole body is rebuilt"
        );
        if id == "e-flag" {
            assert!(pages.text.contains(&"a".repeat(70_000)), "{id}");
        }
    }
}

/// [AC3 integrity] A multi-chunk object whose FIRST chunk is damaged returns no bytes for a
/// LATER page: the answer is an error with no body text. A page read before the damage is the
/// control.
#[tokio::test]
async fn ac3_damage_in_the_first_chunk_denies_a_later_page_with_no_bytes() {
    const NAME: &str = "ac3_damage_in_the_first_chunk_denies_a_later_page";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let fixture = fixture_exact(1_300_000, "ENDMARK-CORRUPT");
    let (session, handle) = offloaded_session(&world, "big.txt", &fixture).await;
    let later: u64 = 1_200_000;

    let good = read_ref_at(&world, &session, &handle, later, "before the damage").await;
    assert!(!good.is_error, "{}", good.content);
    let text = good.content.split_once('\n').expect("a page header").1;
    assert_eq!(
        text,
        &fixture.read[later as usize..later as usize + text.len()]
    );

    let body = world.objects("body").remove(0);
    assert!(
        fs::metadata(&body).unwrap().len() > 1024 * 1024,
        "a multi-chunk object"
    );
    let file = fs::OpenOptions::new().write(true).open(&body).unwrap();
    file.write_at(b"#DAMAGED#", 100).unwrap();
    drop(file);

    let bad = read_ref_at(&world, &session, &handle, later, "after the damage").await;
    assert!(bad.is_error, "{}", bad.content);
    assert!(
        bad.content == DENIED
            || bad.content
                == "the stored tool output failed its integrity check and was not returned",
        "{}",
        bad.content
    );
    for needle in ["[tool output page:", "lorem ipsum", "row 1", "ENDMARK"] {
        assert!(!bad.content.contains(needle), "{needle:?}: {}", bad.content);
    }
}

/// [AC4] A sequence of oversized results beyond the per-session cap is withheld body-free:
/// the first result that does not fit is an error that says so, issues no reference and
/// carries no body text, and no object is stored for it.
#[tokio::test]
async fn ac4_oversized_results_beyond_the_per_session_cap_are_withheld_body_free() {
    const NAME: &str = "ac4_oversized_results_beyond_the_per_session_cap";
    if !landlock(NAME) {
        return;
    }
    const MAX_CALLS: usize = 48;
    let mut world = World::new();
    // The test-instrumentation build honors a small per-session quota for this child only.
    world.envs.push((
        "RUSTAIN_TEST_OFFLOAD_QUOTA_BYTES".to_owned(),
        (8 * 1024 * 1024).to_string(),
    ));
    let fixture = fixture_exact(2 * 1024 * 1024, "ENDMARK-CAP");
    world.write_file("big.txt", &fixture.file);
    let input = world.read_input("big.txt");
    let found: Arc<Mutex<Option<(usize, String)>>> = Arc::new(Mutex::new(None));
    let sink = found.clone();
    let turn = world
        .ask(
            move |index, request| {
                if index > 0 {
                    let last = last_results(request).remove(0);
                    if last.is_error && last.content.contains("withheld") {
                        *sink.lock().unwrap() = Some((index, last.content));
                        return text_step("CAP-REACHED");
                    }
                    if index > MAX_CALLS {
                        return text_step("NO-CAP-WITHIN-BOUND");
                    }
                }
                tools_step(&[call(&format!("cap-{index}"), "Read", input.clone())])
            },
            None,
            "read the same large file repeatedly",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let (index, content) = found.lock().unwrap().clone().unwrap_or_else(|| {
        panic!(
            "no per-session cap was reached within {MAX_CALLS} x 2 MiB: {}",
            turn.ran.all()
        )
    });
    assert!(
        handles_in(&content).is_empty(),
        "a reference was issued past the cap"
    );
    for needle in ["ENDMARK-CAP", "lorem ipsum", "row 0"] {
        assert!(!content.contains(needle), "{needle:?}: {content}");
    }
    assert!(content.len() < 2048, "body-free: {content}");
    assert_eq!(
        world.objects("body").len(),
        index - 1,
        "only the results before the cap were stored"
    );
    assert_eq!(world.objects("receipt").len(), index - 1);
}

/// [AC3/AC4 call-id hygiene] A credential-shaped provider tool_use id with a clean oversized
/// body leaves no credential canary in any receipt or body object. (The saved conversation
/// keeps the provider id because replay must pair it; objects are the receipts' concern.)
#[tokio::test]
async fn ac4_a_credential_shaped_provider_call_id_never_reaches_a_receipt_or_body() {
    const NAME: &str = "ac4_a_credential_shaped_provider_call_id_never_reaches_a_receipt";
    if !landlock(NAME) {
        return;
    }
    let world = World::new();
    let canary = format!("AKIA{}", "ABCDEFGHIJKLMNOP");
    let id = format!("toolu_{canary}");
    let fixture = fixture_exact(T + 4096, "ENDMARK-ID");
    world.write_file("big.txt", &fixture.file);
    let turn = world
        .ask(
            tools_then_text(
                vec![call(&id, "Read", world.read_input("big.txt"))],
                "ID-DONE",
            ),
            None,
            "read with an odd call id",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    let result = last_results(&bodies[1]).remove(0);
    assert_eq!(result.id, id);
    assert_eq!(
        handles_in(&result.content).len(),
        1,
        "a clean oversized body is offloaded whatever the call id: {}",
        result.content
    );
    let objects = capture_objects(&world);
    assert_eq!(objects.len(), 2, "one body and one receipt");
    for (path, bytes) in &objects {
        assert!(
            find(bytes, canary.as_bytes()).is_none() && find(bytes, b"toolu_").is_none(),
            "the provider call id reached {path:?}"
        );
    }
}

// Not witnessable through the real `ask` offline (documented skips, not silent gaps):
// * a mixed text+image oversized result withheld: no builtin tool returns an image in an
//   `ask` turn and no scripted-tool seam exists below the binary (an MCP image tool would be
//   the route; that needs a stdio MCP fixture server);
// * a tainted producer across resume (see the error-shape witness);
// * an ungranted child (see the malformed-reference witness).

// Story 23.3r: hook-ordered settlement witnesses (own file, shares this module's harness).
#[path = "tool_output_offload_settlement.rs"]
mod settlement;
