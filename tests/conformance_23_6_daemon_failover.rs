#![cfg(all(unix, feature = "openai"))]
//! Story 23.6 Verification item 1 (daemon leg) — provider failover through the
//! real `rustain daemon start --foreground` binary, a real local-socket attach
//! and two separately recording scripted loopback providers.
//!
//! Every test drives the built binary (cleared environment, private directories,
//! `tests/common/daemon_proc.rs`) against two scripted OpenAI-compatible
//! loopback listeners (`fo-a`, the primary, and `fo-b`, the alternative) plus the
//! harness's Anthropic stub, which no provider entry names and so must see zero
//! requests. The `[failover]` table is written to the operator's own
//! `<config dir>/config.toml`. A raw, signed trusted-local `ReadWrite`
//! attachment (plus a trusted-local and a peer-tier read-only observer) submits
//! the turn and records every daemon frame, so the notice and the terminal are
//! read from what the daemon actually sent — not from a mock that selects its
//! own fallback. Nothing sleeps for synchronisation: the turn's end is a frame
//! (or the deadline fails the test), and every negative count is taken again
//! after `daemon stop` has ended the process and the attachment reached EOF.
//!
//! Covered (AC2 matrix as reachable through the daemon):
//! * positive control: eligible A failure (503; temporary throttle 429; never
//!   established connection) then B answers — ordered requests with the right
//!   model id on each listener, exactly one body-free switch notice (on the
//!   writer and the observers of that session), one terminal, B's text only;
//! * a daily budget configured => the daemon pins the primary: zero B requests;
//! * negatives with zero replacement requests: hard quota 429, ambiguous drop
//!   after the request was read, disconnect before and after the first token,
//!   an earlier completed tool call followed by a failed continuation, and no
//!   `[failover]` table at all.
//!
//! Not covered here (reported to the orchestrator): a second *session* on the
//! same daemon (one workspace daemon owns one session, so "another session"
//! cannot be attached; the notice's conversation id is asserted equal to the
//! turn's instead), cancellation just before B, content refusal (the
//! OpenAI-compatible adapter has no content-policy class to script), and the
//! money-cap/usage-row accounting of items 4.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustain::adapters::daemon::protocol::{
    AttachMode, ClientFrame, ConnectionTier, DaemonFrame, answer_attach_challenge, read_frame,
    write_frame,
};
use rustain::adapters::rap::IdentityKeyStore;
use rustain::domain::models::{NoticeLevel, StopReason, StreamChunk};
use rustain::infrastructure::paths::workspace_hash;
use rustain::infrastructure::runtime::event_bus::RawEventKind;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};

use crate::common::daemon_proc::{DaemonProc, Env, STUB_API_KEY, Stub};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(60);
const EXIT: Duration = Duration::from_secs(30);

const MODEL_A: &str = "fo-model-a";
const MODEL_B: &str = "fo-model-b";
const PROMPT_CANARY: &str = "FO236-PROMPT-CANARY";
const A_BODY_CANARY: &str = "FO236-A-PROVIDER-BODY-CANARY";
const A_ANSWER: &str = "FO236-ANSWER-FROM-A";
const B_ANSWER: &str = "FO236-ANSWER-FROM-B";
const FILE_CANARY: &str = "FO236-WORKSPACE-FILE-CANARY";
/// Written once, by appending, by the one counted `Bash` call of the tool test.
const EFFECT_TOKEN: &str = "FO236-EFFECT-TOKEN-7f3a91c2";
/// Requests the primary receives for a 429 on this surface. A custom
/// `openai-compatible` entry is built on `StaticChatProfile`, whose
/// `resilience()` is the trait default `None` (`src/adapters/provider/request_profile.rs:85`);
/// `stream_with` (`src/adapters/openai/mod.rs:608-640`) only arms the retrying
/// `exchange`/`first_open` paths for `Some(policy)`, so no 429 or 5xx is ever
/// resent: exactly one request.
const ADMISSION_ATTEMPTS: usize = 1;
const SWITCH_PREFIX: &str = "Provider switch";

// ───────────────────────── scripted loopback provider ─────────────────────────

/// What one scripted listener does with the n-th chat request. The last action
/// repeats, so an adapter-internal resend meets the same answer.
#[derive(Clone)]
enum Action {
    /// 200 SSE stream: `text`, then terminal and usage.
    Answer(String),
    /// 200 SSE stream asking for one non-idempotent `Bash` append of a token.
    EffectTool,
    /// A complete non-2xx HTTP answer.
    Http {
        status: u16,
        headers: Vec<(&'static str, &'static str)>,
        body: String,
    },
    /// Read the whole request, then close the socket without a byte.
    DropAfterRequest,
    /// 200 event-stream headers, then close before any chunk.
    CloseBeforeFirstToken,
    /// 200 event-stream headers and one text chunk, then close without `[DONE]`.
    CloseAfterFirstToken(String),
}

fn sse(chunks: &[Value]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str(&format!("data: {chunk}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn answer_sse(text: &str) -> String {
    sse(&[
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}),
    ])
}

fn effect_tool_sse() -> String {
    sse(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"fo236-read",
            "type":"function","function":{"name":"Bash","arguments":json!({"command":
                format!("printf '%s\\n' {EFFECT_TOKEN} >> effect.log")}).to_string()}}]},
            "finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}),
    ])
}

struct Recorded {
    path: String,
    body: Value,
}

struct ServerState {
    chat: Mutex<Vec<Recorded>>,
    script: Vec<Action>,
    others: AtomicUsize,
}

/// One scripted loopback listener recording every chat request it receives.
struct Server {
    url: String,
    state: Arc<ServerState>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(script: Vec<Action>) -> Self {
        assert!(!script.is_empty());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let state = Arc::new(ServerState {
            chat: Mutex::new(Vec::new()),
            script,
            others: AtomicUsize::new(0),
        });
        let shared = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, shared.clone()));
            }
        });
        Self { url, state, task }
    }

    /// A base URL on which nothing listens: connecting is refused outright.
    async fn dead_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind port");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        drop(listener);
        url
    }

    /// Every chat request in arrival order.
    fn chat(&self) -> Vec<Value> {
        self.state
            .chat
            .lock()
            .unwrap()
            .iter()
            .map(|r| {
                assert!(
                    r.path.ends_with("/chat/completions"),
                    "unexpected request path {}",
                    r.path
                );
                r.body.clone()
            })
            .collect()
    }

    fn chat_count(&self) -> usize {
        self.state.chat.lock().unwrap().len()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_chunked(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let line_end = find(&raw[pos..], b"\r\n")?;
        let size_text = std::str::from_utf8(&raw[pos..pos + line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        pos += line_end + 2;
        if size == 0 {
            return Some(out);
        }
        if raw.len() < pos + size + 2 {
            return None;
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size + 2;
    }
}

/// One HTTP/1.1 request: `(method, path, body)`; `None` if the peer went away.
async fn read_request(socket: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            break end;
        }
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_owned();
    let path = request_line.next()?.to_owned();
    let (mut length, mut chunked) = (0usize, false);
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
            if name == "content-length" {
                length = value.parse().ok()?;
            } else if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    let mut body = buf[head_end + 4..].to_vec();
    if chunked {
        loop {
            if let Some(decoded) = decode_chunked(&body) {
                return Some((method, path, decoded));
            }
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }
    while body.len() < length {
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    Some((method, path, body))
}

async fn respond(
    socket: &mut TcpStream,
    status: u16,
    content_type: &str,
    extra: &[(&str, &str)],
    body: &str,
) {
    let mut head = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn serve(mut socket: TcpStream, state: Arc<ServerState>) {
    let Some((method, path, body)) = read_request(&mut socket).await else {
        return;
    };
    if method != "POST" {
        // Readiness / catalogue probes: answered, never counted as a chat request.
        state.others.fetch_add(1, Ordering::SeqCst);
        respond(&mut socket, 200, "application/json", &[], r#"{"data":[]}"#).await;
        return;
    }
    let action = {
        let mut chat = state.chat.lock().unwrap();
        let index = chat.len();
        chat.push(Recorded {
            path,
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        });
        state.script[index.min(state.script.len() - 1)].clone()
    };
    match action {
        Action::Answer(text) => {
            respond(
                &mut socket,
                200,
                "text/event-stream",
                &[],
                &answer_sse(&text),
            )
            .await
        }
        Action::EffectTool => {
            respond(
                &mut socket,
                200,
                "text/event-stream",
                &[],
                &effect_tool_sse(),
            )
            .await
        }
        Action::Http {
            status,
            headers,
            body,
        } => respond(&mut socket, status, "application/json", &headers, &body).await,
        Action::DropAfterRequest => {
            let _ = socket.shutdown().await;
        }
        Action::CloseBeforeFirstToken => {
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
                .await;
            let _ = socket.shutdown().await;
        }
        Action::CloseAfterFirstToken(text) => {
            let chunk =
                json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]});
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {chunk}\n\n"
                    )
                    .as_bytes(),
                )
                .await;
            let _ = socket.shutdown().await;
        }
    }
}

fn unavailable() -> Action {
    Action::Http {
        status: 503,
        headers: vec![],
        body: json!({"error":{"message":A_BODY_CANARY}}).to_string(),
    }
}

// ───────────────────────────── daemon fixture ─────────────────────────────

struct Fx {
    env: Env,
    stub: Stub,
    a: Server,
    b: Server,
    daemon: Option<DaemonProc>,
    /// Operator config root, kept alive for the daemon's lifetime.
    _config_root: tempfile::TempDir,
    /// The daemon's captured stdout/stderr, kept once it has exited.
    daemon_log: String,
    /// Replacement requests that must have arrived (and been answered) before the
    /// turn is considered over; 0 for scenarios that expect none.
    wait_b: usize,
}

/// `[provider.*]` for both entries and, unless `failover` is false, the route
/// `fo-a/fo-model-a -> fo-b/fo-model-b`. `a_url` is the primary's base URL.
fn config_text(a_url: &str, b_url: &str, failover: bool, daily: bool) -> String {
    let mut text = format!("model = {MODEL_A:?}\n");
    for (id, model, url) in [("fo-a", MODEL_A, a_url), ("fo-b", MODEL_B, b_url)] {
        text.push_str(&format!(
            "[provider.{id}]\nprovider_id = {id:?}\nkind = \"openai-compatible\"\n\
             model_id = {model:?}\napi_key_env = \"\"\nsupports_tools = true\n\
             context_window = 32768\ndiscover_models = false\nbase_url = \"{url}/v1\"\n"
        ));
    }
    if failover {
        text.push_str(&format!(
            "[[failover.routes]]\nprovider = \"fo-a\"\nmodel = {MODEL_A:?}\n\
             alternatives = [{{ provider = \"fo-b\", model = {MODEL_B:?} }}]\n"
        ));
    }
    if daily {
        // A capped daemon holds every request's worst case against the cap before sending it, so
        // the models must be priced: an unpriced one is refused before it is sent.
        text.push_str("[budget]\ndaily_limit_usd = 100.0\n");
        for model in [MODEL_A, MODEL_B] {
            text.push_str(&format!(
                "[pricing.{model:?}]\ninput_per_million = 1.0\noutput_per_million = 1.0\n"
            ));
        }
    }
    text
}

impl Fx {
    async fn start(a: Vec<Action>, b: Vec<Action>, failover: bool, daily: bool) -> Self {
        let a = Server::start(a).await;
        let b = Server::start(b).await;
        Self::start_with(a.url.clone(), a, b, failover, daily).await
    }

    /// Like [`Fx::start`] but the primary entry points at `a_url` (which may be
    /// a dead port); `a` is the (then unused) recording listener.
    async fn start_with(a_url: String, a: Server, b: Server, failover: bool, daily: bool) -> Self {
        let stub = Stub::start().await;
        let mut env = Env::new(&stub);
        // The harness's own config dir lives under /tmp, a sandbox writable root, so
        // the daemon would treat its `[failover]` as untrusted (not operator-owned)
        // and ignore it. The operator's config root must sit outside every
        // writable root and the workspace, exactly like the ask fixtures.
        let config_root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("config root");
        let config_dir = config_root
            .path()
            .canonicalize()
            .expect("canonical config root");
        env.set_extra_env(
            "RUSTAIN_CONFIG_DIR",
            config_dir.to_str().expect("utf-8 path"),
        );
        std::fs::write(
            config_dir.join("config.toml"),
            config_text(&a_url, &b.url, failover, daily),
        )
        .expect("write operator config");
        std::fs::write(
            env.workspace.join("fixture.txt"),
            format!("{FILE_CANARY}\n"),
        )
        .expect("write workspace fixture");
        let mut daemon = env.spawn_daemon_foreground_default();
        daemon.wait_ready(&env, START).await;
        Self {
            env,
            stub,
            a,
            b,
            daemon: Some(daemon),
            _config_root: config_root,
            daemon_log: String::new(),
            wait_b: 0,
        }
    }

    fn socket(&self) -> std::path::PathBuf {
        self.env
            .data_dir
            .join("daemons")
            .join(format!("{}.sock", workspace_hash(&self.env.workspace)))
    }

    /// A signed attach with the machine identity; the grant is asserted.
    async fn attach(&self, tier: ConnectionTier, want_writer: bool) -> UnixStream {
        attach(&self.env.data_dir, &self.socket(), tier, want_writer).await
    }

    /// Stop the daemon and wait for it to exit (idempotent).
    async fn stop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let stopped = self.env.daemon_stop().await;
            assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
            daemon.proc.wait_exit(EXIT).await;
            self.daemon_log = daemon.proc.diagnostics();
        }
    }

    fn assert_unrelated_listener_untouched(&self) {
        assert!(
            self.stub.requests().is_empty() && self.stub.probes() == 0,
            "the Anthropic stub (no provider entry names it) received traffic"
        );
    }
}

trait SpawnDefault {
    fn spawn_daemon_foreground_default(&self) -> DaemonProc;
}

impl SpawnDefault for Env {
    /// `rustain daemon start --foreground` with the default profile, exactly like
    /// the daemon trace witnesses.
    fn spawn_daemon_foreground_default(&self) -> DaemonProc {
        DaemonProc {
            proc: self.spawn(&["daemon", "start", "--foreground"], false),
        }
    }
}

async fn attach(
    data_dir: &Path,
    socket: &Path,
    tier: ConnectionTier,
    want_writer: bool,
) -> UnixStream {
    // The pid file (the harness's readiness marker) can precede the socket under
    // load: poll the external socket until it accepts, bounded.
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match UnixStream::connect(socket).await {
            Ok(stream) => break stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && tokio::time::Instant::now() < end =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("connect to the daemon socket: {error}"),
        }
    };
    let signer = IdentityKeyStore::new(data_dir)
        .load_or_generate()
        .expect("machine identity key");
    {
        let (mut read, mut write) = stream.split();
        tokio::time::timeout(
            START,
            answer_attach_challenge(&mut read, &mut write, !want_writer, tier, &signer),
        )
        .await
        .expect("attach deadline")
        .expect("signed attach");
    }
    let ack = tokio::time::timeout(START, read_frame::<_, DaemonFrame>(&mut stream))
        .await
        .expect("ack deadline")
        .expect("decode ack");
    match ack {
        Some(DaemonFrame::AttachAck { granted_mode, .. }) => {
            let wanted = if want_writer {
                AttachMode::ReadWrite
            } else {
                AttachMode::ReadOnly
            };
            assert_eq!(granted_mode, wanted, "unexpected attach grant");
        }
        other => panic!("AttachAck expected, got {other:?}"),
    }
    stream
}

// ───────────────────────────── frame observation ─────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Text(String),
    Complete,
    Error(String),
    Notice { level: NoticeLevel, message: String },
    ToolResult(String),
}

struct Observed {
    /// `(conversation id of the raw event, observation)`, in arrival order.
    seen: Vec<(Option<String>, Seen)>,
    /// `Debug` text of every frame, for leak scans.
    raw: String,
}

impl Observed {
    fn new() -> Self {
        Self {
            seen: Vec::new(),
            raw: String::new(),
        }
    }

    fn push(&mut self, frame: &DaemonFrame) {
        self.raw.push_str(&format!("{frame:?}\n"));
        let DaemonFrame::Event(raw) = frame else {
            return;
        };
        let seen = match &raw.kind {
            RawEventKind::Provider(StreamChunk::Text { content, .. }) => {
                Seen::Text(content.clone())
            }
            // A `ToolUse` completion only closes one model request of a longer turn: the
            // tool result and the continuation still follow, so it is not the turn's end.
            RawEventKind::Provider(StreamChunk::TurnComplete {
                stop_reason: StopReason::ToolUse,
                explicit_terminal: true,
            }) => return,
            RawEventKind::Provider(StreamChunk::TurnComplete { .. }) => Seen::Complete,
            RawEventKind::Provider(StreamChunk::Error { content }) => Seen::Error(content.clone()),
            RawEventKind::Provider(StreamChunk::ToolResult { content, .. }) => {
                Seen::ToolResult(content.clone())
            }
            RawEventKind::SystemNotice { level, message } => Seen::Notice {
                level: *level,
                message: message.clone(),
            },
            _ => return,
        };
        self.seen.push((raw.conversation_id.clone(), seen));
    }

    fn texts(&self) -> String {
        self.seen
            .iter()
            .filter_map(|(_, s)| match s {
                Seen::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    fn completes(&self) -> usize {
        self.seen
            .iter()
            .filter(|(_, s)| *s == Seen::Complete)
            .count()
    }

    fn notices(&self) -> Vec<(Option<String>, NoticeLevel, String)> {
        self.seen
            .iter()
            .filter_map(|(c, s)| match s {
                Seen::Notice { level, message } => Some((c.clone(), *level, message.clone())),
                _ => None,
            })
            .collect()
    }

    fn switch_notices(&self) -> Vec<(Option<String>, String)> {
        self.notices()
            .into_iter()
            .filter(|(_, _, m)| m.starts_with(SWITCH_PREFIX))
            .map(|(c, _, m)| (c, m))
            .collect()
    }

    /// The turn has ended as far as the client can tell: a terminal chunk, an
    /// error chunk, or any notice (a failover stop or refusal is one).
    fn turn_over(&self) -> bool {
        self.seen
            .iter()
            .any(|(_, s)| matches!(s, Seen::Complete | Seen::Error(_) | Seen::Notice { .. }))
    }
}

/// Read frames until `done` holds (or fail at the deadline).
async fn read_until(stream: &mut UnixStream, obs: &mut Observed, done: impl Fn(&Observed) -> bool) {
    let end = tokio::time::Instant::now() + TURN;
    while !done(obs) {
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        let frame = tokio::time::timeout(left, read_frame::<_, DaemonFrame>(stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for the turn to end\n{}", obs.raw))
            .expect("decode daemon frame")
            .unwrap_or_else(|| panic!("daemon closed the attachment early\n{}", obs.raw));
        if let DaemonFrame::ApprovalRequest { request_id, .. } = &frame {
            // The writer answers the daemon's tool approval (exactly one effect call).
            write_frame(
                stream,
                &ClientFrame::ApprovalResponse {
                    request_id: request_id.clone(),
                    outcome: rustain::domain::models::ApprovalOutcome::Once,
                },
            )
            .await
            .expect("answer the approval");
        }
        obs.push(&frame);
    }
}

/// Read to EOF (the daemon has been stopped, so this is bounded).
async fn drain(stream: &mut UnixStream, obs: &mut Observed) {
    loop {
        match tokio::time::timeout(TURN, read_frame::<_, DaemonFrame>(stream))
            .await
            .expect("attachment must reach EOF after daemon stop")
        {
            Ok(Some(frame)) => obs.push(&frame),
            Ok(None) | Err(_) => return,
        }
    }
}

/// One whole scenario: submit `prompt` on a writer attachment with observers
/// attached, wait until the turn ends, stop the daemon and drain everything.
struct Outcome {
    writer: Observed,
    local_observer: Observed,
    peer_observer: Observed,
}

async fn run_turn(fx: &mut Fx, prompt: &str, wait_a: usize) -> Outcome {
    let mut writer = fx.attach(ConnectionTier::TrustedLocal, true).await;
    let mut local = fx.attach(ConnectionTier::TrustedLocal, false).await;
    let mut peer = fx.attach(ConnectionTier::Peer, false).await;
    write_frame(
        &mut writer,
        &ClientFrame::UserMessage {
            text: prompt.to_owned(),
            images: vec![],
        },
    )
    .await
    .expect("submit the turn");
    // Reading (and answering tool approvals) is what drives the turn, so the wait
    // for the primary's requests is part of the read loop, not a separate wait.
    let mut w = Observed::new();
    // A switch notice precedes the replacement request, so "turn over" alone can
    // fire before B is asked: when a replacement is expected, also require its
    // request and the terminal (bounded by `read_until`'s deadline, which covers
    // the connect-failure backoff of the dead-port scenario).
    let (a_server, b_server, wait_b) = (&fx.a, &fx.b, fx.wait_b);
    read_until(&mut writer, &mut w, |o| {
        o.turn_over()
            && a_server.chat_count() >= wait_a
            && b_server.chat_count() >= wait_b
            && (wait_b == 0 || o.completes() >= 1)
    })
    .await;
    fx.stop().await;
    let (mut l, mut p) = (Observed::new(), Observed::new());
    drain(&mut writer, &mut w).await;
    drain(&mut local, &mut l).await;
    drain(&mut peer, &mut p).await;
    Outcome {
        writer: w,
        local_observer: l,
        peer_observer: p,
    }
}

// ───────────────────────────── assertions ─────────────────────────────

fn assert_body_free(message: &str) {
    for forbidden in [
        PROMPT_CANARY,
        A_BODY_CANARY,
        A_ANSWER,
        B_ANSWER,
        FILE_CANARY,
        STUB_API_KEY,
        "127.0.0.1",
        "http://",
        "https://",
        "Bearer",
        "api_key",
    ] {
        assert!(
            !message.contains(forbidden),
            "a failover notice must be body-free, found {forbidden:?} in {message:?}"
        );
    }
}

/// A notice produced by the failover module (fixed leads of `domain::models::failover`).
fn is_failover_notice(message: &str) -> bool {
    [
        SWITCH_PREFIX,
        "Provider failover stopped",
        "Provider failover refused",
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix))
}

fn model_of(request: &Value) -> &str {
    request["model"].as_str().expect("request model")
}

fn assert_prompt(request: &Value) {
    assert!(
        request.to_string().contains(PROMPT_CANARY),
        "the user prompt is missing from a provider request"
    );
}

/// No provider text, provider body, prompt or file content may reach any frame
/// the daemon sent, beyond what the answer itself legitimately is.
fn assert_no_leak(outcome: &Outcome, fx: &Fx, allow: &[&str]) {
    let daemon = &fx.daemon_log;
    for (name, text) in [
        ("writer frames", &outcome.writer.raw),
        ("local observer frames", &outcome.local_observer.raw),
        ("peer observer frames", &outcome.peer_observer.raw),
    ] {
        for secret in [A_BODY_CANARY, STUB_API_KEY] {
            if !allow.contains(&secret) {
                assert!(!text.contains(secret), "{secret} leaked into {name}");
            }
        }
        // A routed turn never forwards raw provider failure text (upstream URL).
        if !allow.contains(&A_BODY_CANARY) {
            assert!(
                !text.contains("127.0.0.1"),
                "an upstream URL leaked into {name}"
            );
        }
    }
    assert!(
        !daemon.contains(A_BODY_CANARY) && !daemon.contains(STUB_API_KEY),
        "a provider body or credential reached the daemon's stdout/stderr"
    );
}

/// Every attachment authorised to receive turn frames (the same session's
/// observers) must have received the one switch notice, the one terminal and
/// only the alternative's text: a dropped observer stream fails here.
fn assert_observers_saw_the_switch(out: &Outcome, conversation: &Option<String>) {
    for (name, obs) in [
        ("local observer", &out.local_observer),
        ("peer observer", &out.peer_observer),
    ] {
        let switches = obs.switch_notices();
        assert_eq!(
            switches.len(),
            1,
            "{name}: expected one notice\n{}",
            obs.raw
        );
        assert_eq!(
            &switches[0].0, conversation,
            "{name}: another session's notice"
        );
        assert_body_free(&switches[0].1);
        assert_eq!(
            obs.completes(),
            1,
            "{name}: expected one terminal\n{}",
            obs.raw
        );
        assert_eq!(obs.texts(), B_ANSWER, "{name}: answer text");
    }
}

/// Zero replacement requests, taken after the process ended, with the third
/// listener untouched and no switch notice anywhere.
fn assert_no_replacement(fx: &Fx, outcome: &Outcome, a_requests: usize) {
    assert_eq!(fx.a.chat_count(), a_requests, "requests at the primary");
    assert_eq!(fx.b.chat_count(), 0, "a replacement request was admitted");
    fx.assert_unrelated_listener_untouched();
    for (name, obs) in [
        ("writer", &outcome.writer),
        ("local observer", &outcome.local_observer),
        ("peer observer", &outcome.peer_observer),
    ] {
        assert!(
            obs.turn_over(),
            "{name} never saw the turn's terminal outcome\n{}",
            obs.raw
        );
        assert!(
            obs.switch_notices().is_empty(),
            "{name} saw a switch notice: {:?}",
            obs.switch_notices()
        );
        assert!(
            !obs.texts().contains(B_ANSWER),
            "{name} saw an answer from the alternative"
        );
    }
    for (_, _, message) in outcome.writer.notices() {
        if is_failover_notice(&message) {
            assert_body_free(&message);
        }
    }
}

// ───────────────────────────── positive controls ─────────────────────────────

/// A fails eligibly, B answers. Shared by the three eligible classes.
async fn positive_control(a_script: Vec<Action>, a_min_requests: usize, a_exact: Option<usize>) {
    let mut fx = Fx::start(a_script, vec![Action::Answer(B_ANSWER.into())], true, false).await;
    fx.wait_b = 1;
    let prompt = format!("please answer {PROMPT_CANARY}");
    let out = run_turn(&mut fx, &prompt, a_min_requests).await;

    // Ordered requests with the right model on each listener.
    let a = fx.a.chat();
    let b = fx.b.chat();
    match a_exact {
        Some(n) => assert_eq!(a.len(), n, "requests at the primary"),
        None => assert!(a.len() >= a_min_requests, "primary saw {}", a.len()),
    }
    assert_eq!(b.len(), 1, "exactly one replacement request");
    assert!(a.iter().all(|r| model_of(r) == MODEL_A), "primary model id");
    assert_eq!(model_of(&b[0]), MODEL_B, "replacement model id");
    assert_prompt(&a[0]);
    assert_prompt(&b[0]);
    fx.assert_unrelated_listener_untouched();

    // The writer: one body-free switch notice, before B's answer, one terminal.
    let w = &out.writer;
    let switches = w.switch_notices();
    assert_eq!(switches.len(), 1, "one switch notice: {:?}", w.notices());
    assert_body_free(&switches[0].1);
    assert!(
        switches[0].1.contains(&format!("fo-a/{MODEL_A}"))
            && switches[0].1.contains(&format!("fo-b/{MODEL_B}")),
        "the notice names the old and new target: {}",
        switches[0].1
    );
    assert_eq!(w.completes(), 1, "exactly one terminal\n{}", w.raw);
    assert_eq!(
        w.texts(),
        B_ANSWER,
        "only the alternative's answer is shown"
    );
    let notice_at = w
        .seen
        .iter()
        .position(|(_, s)| matches!(s, Seen::Notice { message, .. } if message.starts_with(SWITCH_PREFIX)))
        .unwrap();
    let text_at = w
        .seen
        .iter()
        .position(|(_, s)| matches!(s, Seen::Text(_)))
        .unwrap();
    let done_at = w
        .seen
        .iter()
        .position(|(_, s)| *s == Seen::Complete)
        .unwrap();
    assert!(
        notice_at < text_at && text_at < done_at,
        "notice, answer, terminal"
    );
    // The notice belongs to the turn's own session.
    assert_eq!(
        switches[0].0, w.seen[text_at].0,
        "notice and answer share a session"
    );
    assert!(switches[0].0.is_some(), "the notice names its conversation");

    // The same session's observers each see the same single notice and terminal.
    assert_observers_saw_the_switch(&out, &switches[0].0);
    assert_no_leak(&out, &fx, &[]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_unavailable_at_primary_then_alternative_answers() {
    // Routed calls never resend after a received 5xx: exactly one primary request.
    positive_control(vec![unavailable()], 1, Some(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typed_temporary_throttle_at_primary_then_alternative_answers() {
    // A 429 admission rejection is resent before acceptance (zero hint => no
    // wait) up to the transport's documented attempt count, then surfaces typed.
    positive_control(
        vec![Action::Http {
            status: 429,
            headers: vec![("retry-after", "0")],
            body: json!({"error":{"type":"rate_limit_error","message":A_BODY_CANARY}}).to_string(),
        }],
        ADMISSION_ATTEMPTS,
        Some(ADMISSION_ATTEMPTS),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connection_never_established_to_primary_then_alternative_answers() {
    let dead = Server::dead_url().await;
    let a = Server::start(vec![unavailable()]).await; // recording listener: must stay empty
    let b = Server::start(vec![Action::Answer(B_ANSWER.into())]).await;
    let mut fx = Fx::start_with(dead, a, b, true, false).await;
    fx.wait_b = 1;
    let out = run_turn(&mut fx, &format!("please answer {PROMPT_CANARY}"), 0).await;
    assert_eq!(fx.a.chat_count(), 0, "nothing listens at the primary");
    let b = fx.b.chat();
    assert_eq!(b.len(), 1, "exactly one replacement request");
    assert_eq!(model_of(&b[0]), MODEL_B);
    assert_prompt(&b[0]);
    assert_eq!(
        out.writer.switch_notices().len(),
        1,
        "{:?}",
        out.writer.notices()
    );
    assert_body_free(&out.writer.switch_notices()[0].1);
    assert_eq!(out.writer.completes(), 1);
    assert_eq!(out.writer.texts(), B_ANSWER);
    assert_observers_saw_the_switch(&out, &out.writer.switch_notices()[0].0);
    fx.assert_unrelated_listener_untouched();
    assert_no_leak(&out, &fx, &[]);
}

// ───────────────────────────── daily budget ─────────────────────────────

/// A daemon daily budget is not enforced at a replacement admission, so a
/// configured limit pins the primary: the eligible failure ends the turn and no
/// alternative is offered. The limit here is far from reached, so this also
/// pins the *current*, by-design behaviour (pinned, not "rechecked": the daemon has
/// no surface that enforces the daily limit at a replacement admission, so there
/// is no successful capped switch on this surface to distinguish it from
/// "disabled"; a rechecking daemon would need its own witness) that "limit not reached" does not unlock the
/// switch on this surface (`src/adapters/daemon/runtime.rs`: `route.pinned()`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daily_budget_pins_the_primary_by_design() {
    let mut fx = Fx::start(
        vec![unavailable()],
        vec![Action::Answer(B_ANSWER.into())],
        true,
        true,
    )
    .await;
    let out = run_turn(&mut fx, &format!("please answer {PROMPT_CANARY}"), 1).await;
    assert_no_replacement(&fx, &out, 1);
    assert_eq!(out.writer.texts(), "", "no answer text");
    assert_no_leak(&out, &fx, &[]);
}

/// Control for the test above: the very same route without a daily budget does
/// switch, so the zero B requests there are owed to the budget alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_route_without_daily_budget_switches() {
    let mut fx = Fx::start(
        vec![unavailable()],
        vec![Action::Answer(B_ANSWER.into())],
        true,
        false,
    )
    .await;
    fx.wait_b = 1;
    let out = run_turn(&mut fx, &format!("please answer {PROMPT_CANARY}"), 1).await;
    assert_eq!(fx.a.chat_count(), 1);
    assert_eq!(fx.b.chat_count(), 1);
    assert_eq!(out.writer.switch_notices().len(), 1);
}

// ───────────────────────────── negative controls ─────────────────────────────

async fn negative(a_script: Vec<Action>, a_requests: usize, failover: bool) -> (Fx, Outcome) {
    let mut fx = Fx::start(
        a_script,
        vec![Action::Answer(B_ANSWER.into())],
        failover,
        false,
    )
    .await;
    let out = run_turn(&mut fx, &format!("please answer {PROMPT_CANARY}"), 1).await;
    assert_no_replacement(&fx, &out, a_requests);
    // Without a route the ordinary provider error rendering applies unchanged.
    let allow: &[&str] = if failover { &[] } else { &[A_BODY_CANARY] };
    assert_no_leak(&out, &fx, allow);
    (fx, out)
}

/// Hard quota (an exhausted-quota 429) is not a temporary throttle even with a
/// retry hint: the turn stops at A.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hard_quota_at_primary_is_terminal() {
    negative(
        vec![Action::Http {
            status: 429,
            headers: vec![("retry-after", "0")],
            body: json!({"error":{"type":"insufficient_quota","code":"insufficient_quota",
                "message":A_BODY_CANARY}})
            .to_string(),
        }],
        ADMISSION_ATTEMPTS,
        true,
    )
    .await;
}

/// An opaque 429 (neither a typed temporary class nor a quota label) is terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opaque_rate_limit_without_typed_evidence_is_terminal() {
    negative(
        vec![Action::Http {
            status: 429,
            headers: vec![("retry-after", "0")],
            body: json!({"error":{"message":A_BODY_CANARY}}).to_string(),
        }],
        ADMISSION_ATTEMPTS,
        true,
    )
    .await;
}

/// The request reached the primary, which closed the socket without answering:
/// delivery may have happened, so the outcome is ambiguous and terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ambiguous_drop_after_the_request_is_terminal() {
    negative(vec![Action::DropAfterRequest], 1, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnect_before_the_first_token_is_terminal() {
    negative(vec![Action::CloseBeforeFirstToken], 1, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnect_after_the_first_token_is_terminal() {
    let (_fx, out) = negative(vec![Action::CloseAfterFirstToken(A_ANSWER.into())], 1, true).await;
    // What the client already saw is the primary's own fragment, never B's.
    assert!(!out.writer.texts().contains(B_ANSWER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authentication_failure_at_primary_is_terminal() {
    negative(
        vec![Action::Http {
            status: 401,
            headers: vec![],
            body: json!({"error":{"message":A_BODY_CANARY}}).to_string(),
        }],
        1,
        true,
    )
    .await;
}

/// Without a `[failover]` table the same eligible 503 simply ends the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_failover_table_means_no_alternative() {
    let (_fx, out) = negative(vec![unavailable()], 1, false).await;
    assert!(
        out.writer
            .notices()
            .iter()
            .all(|(_, _, m)| !m.starts_with(SWITCH_PREFIX))
    );
}

/// The primary answers with a real, non-idempotent tool call (`Bash` appends a
/// unique token to `effect.log`); the daemon runs it exactly once, and the
/// continuation then fails eligibly: a tool effect already exists, so no
/// replacement is admitted and the effect is not repeated.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tool_call_then_failed_continuation_admits_no_replacement() {
    let mut fx = Fx::start(
        vec![Action::EffectTool, unavailable()],
        vec![Action::Answer(B_ANSWER.into())],
        true,
        false,
    )
    .await;
    let out = run_turn(&mut fx, &format!("please run {PROMPT_CANARY}"), 2).await;
    assert_no_replacement(&fx, &out, 2);
    let effect = std::fs::read_to_string(fx.env.workspace.join("effect.log"))
        .expect("the counted tool call ran");
    assert_eq!(
        effect,
        format!("{EFFECT_TOKEN}\n"),
        "exactly one execution of the effect"
    );
    assert!(
        out.writer
            .seen
            .iter()
            .any(|(_, s)| matches!(s, Seen::ToolResult(_))),
        "the client saw the tool result"
    );
    assert_no_leak(&out, &fx, &[]);
}
