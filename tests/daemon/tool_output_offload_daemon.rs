#![cfg(all(
    unix,
    target_os = "linux",
    feature = "tool-output-offload",
    feature = "sandbox",
    feature = "openai"
))]
//! Story 23.3 AC6 (daemon leg) — tool-output offload through the real
//! `rustain daemon start --foreground` binary, a signed local-socket attachment and a scripted
//! loopback OpenAI-compatible provider.
//!
//! The model reads a file larger than the offload threshold; the next provider request carries
//! a marked excerpt and a reference, a second turn pages the stored output with
//! `ReadToolOutput` (the bytes equal the stored bytes at that offset), and after the daemon is
//! stopped and started again a third turn pages the same reference out of the resumed history.
//! Everything observed is a provider request body or a frame the daemon sent.
//!
//! The store is enabled only behind an enforcing Landlock sandbox: without Landlock the test
//! prints `SKIPPED` and returns (`RUSTAIN_REQUIRE_LANDLOCK=1` turns that into a failure).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustain::adapters::daemon::protocol::{
    AttachMode, ClientFrame, ConnectionTier, DaemonFrame, answer_attach_challenge, read_frame,
    write_frame,
};
use rustain::adapters::rap::IdentityKeyStore;
use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use rustain::domain::models::StreamChunk;
use rustain::infrastructure::paths::workspace_hash;
use rustain::infrastructure::runtime::event_bus::RawEventKind;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::common::daemon_proc::{DaemonProc, Env, Stub};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(60);
const EXIT: Duration = Duration::from_secs(30);
const MODEL: &str = "off233-model";
const FIRST: &str = "OFF233-PROMPT-ONE";
const SECOND: &str = "OFF233-PROMPT-TWO";
const THIRD: &str = "OFF233-PROMPT-THREE";
const HANG: &str = "OFF233-PROMPT-HANG";
const PLAIN: &str = "OFF233-PROMPT-PLAIN";
const DONE_PLAIN: &str = "OFF233-ANSWER-PLAIN";
const DONE_ONE: &str = "OFF233-ANSWER-ONE";
const DONE_PAGED: &str = "OFF233-ANSWER-PAGED";
const LINES: usize = 1300;
const PAGE_AT: usize = 20_000;
const PAGE_LEN: usize = 64;

fn filler(n: usize) -> String {
    format!("row {n:05} lorem ipsum dolor sit amet consectetur adipiscing elit")
}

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

fn handle_in(text: &str) -> Option<String> {
    let at = text.find("tout1-")?;
    Some(text.get(at..at + "tout1-".len() + 32)?.to_owned())
}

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
                page(&handle_in(&last["content"].to_string()).expect("excerpt reference"))
            }
            Some("c-page") => text_reply(DONE_PAGED),
            other => panic!("unexpected tool result {other:?}"),
        },
        _ => {
            let prompt = last.to_string();
            if prompt.contains(FIRST) || prompt.contains(HANG) {
                tool_reply(
                    "c-read",
                    "Read",
                    &json!({"file_path": file, "limit": 100_000}),
                )
            } else if prompt.contains(SECOND) || prompt.contains(THIRD) {
                page(&handle_in(&body.to_string()).expect("history carries the reference"))
            } else {
                text_reply(if prompt.contains(PLAIN) {
                    DONE_PLAIN
                } else {
                    DONE_ONE
                })
            }
        }
    }
}

async fn attach(data_dir: &Path, socket: &Path) -> UnixStream {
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
            answer_attach_challenge(
                &mut read,
                &mut write,
                false,
                ConnectionTier::TrustedLocal,
                &signer,
            ),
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
            assert_eq!(
                granted_mode,
                AttachMode::ReadWrite,
                "unexpected attach grant"
            );
        }
        other => panic!("AttachAck expected, got {other:?}"),
    }
    stream
}

/// Submit `prompt` and read frames until a text chunk carries `done`, then until the turn's
/// terminal chunk. Returns the Debug text of every frame (for leak scans).
async fn turn(stream: &mut UnixStream, prompt: &str, done: &str) -> String {
    write_frame(
        stream,
        &ClientFrame::UserMessage {
            text: prompt.to_owned(),
            images: vec![],
        },
    )
    .await
    .expect("submit the turn");
    let end = tokio::time::Instant::now() + TURN;
    let (mut raw, mut text, mut complete) = (String::new(), String::new(), false);
    while !(text.contains(done) && complete) {
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        let frame = tokio::time::timeout(left, read_frame::<_, DaemonFrame>(stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {done}\n{raw}"))
            .expect("decode daemon frame")
            .unwrap_or_else(|| panic!("daemon closed the attachment early\n{raw}"));
        raw.push_str(&format!("{frame:?}\n"));
        if let DaemonFrame::Event(event) = &frame {
            match &event.kind {
                RawEventKind::Provider(StreamChunk::Text { content, .. }) => {
                    text.push_str(content);
                }
                RawEventKind::Provider(StreamChunk::TurnComplete { .. }) if text.contains(done) => {
                    complete = true;
                }
                _ => {}
            }
        }
    }
    raw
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

fn objects(data: &Path, ext: &str) -> usize {
    fn walk(dir: &Path, ext: &str, count: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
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
    walk(&data.join("session-stores"), ext, &mut count);
    count
}

struct Fx {
    server: MockServer,
    stub: Stub,
    env: Env,
    bodies: Arc<Mutex<Vec<Value>>>,
    socket: std::path::PathBuf,
    /// The operator's config root, kept alive for the test.
    _config_root: tempfile::TempDir,
}

impl Fx {
    async fn new() -> Self {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&server)
            .await;
        let stub = Stub::start().await;
        let mut env = Env::new(&stub);
        // The operator's config root sits outside every writable root (like the ask fixtures).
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
            format!(
                "model = {MODEL:?}\n[provider.off]\nprovider_id = \"off\"\n\
                 kind = \"openai-compatible\"\nmodel_id = {MODEL:?}\napi_key_env = \"\"\n\
                 supports_tools = true\ncontext_window = 200000\ndiscover_models = false\n\
                 base_url = \"{}/v1\"\n",
                server.uri()
            ),
        )
        .expect("write operator config");
        let big = env.workspace.join("big.txt");
        std::fs::write(&big, (1..=LINES).map(filler).collect::<Vec<_>>().join("\n"))
            .expect("write the big file");
        let file = big.display().to_string();
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        {
            let bodies = bodies.clone();
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(move |request: &Request| {
                    let body: Value = serde_json::from_slice(&request.body).expect("JSON body");
                    let reply = next_step(&body, &file);
                    // The request that follows the interrupted turn's `Read` result never
                    // answers.
                    let hangs = body.to_string().contains(HANG)
                        && body["messages"]
                            .as_array()
                            .and_then(|m| m.last())
                            .is_some_and(|m| m["role"] == "tool");
                    bodies.lock().unwrap().push(body);
                    let template =
                        ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream");
                    if hangs {
                        template.set_delay(Duration::from_secs(300))
                    } else {
                        template
                    }
                })
                .mount(&server)
                .await;
        }
        let socket = env
            .data_dir
            .join("daemons")
            .join(format!("{}.sock", workspace_hash(&env.workspace)));
        Self {
            server,
            stub,
            env,
            bodies,
            socket,
            _config_root: config_root,
        }
    }
}

#[tokio::test]
async fn daemon_offloads_an_oversized_result_pages_it_and_pages_it_again_after_a_restart() {
    const NAME: &str =
        "daemon_offloads_an_oversized_result_pages_it_and_pages_it_again_after_a_restart";
    if !require_landlock(NAME, MIN_ABI) {
        eprintln!("SKIPPED {NAME}: Landlock ABI {MIN_ABI} is unavailable");
        return;
    }
    let fx = Fx::new().await;
    let Fx {
        server: _server,
        stub,
        env,
        bodies,
        socket,
        ..
    } = fx;
    let whole = rendering();
    assert!(whole.len() > 64 * 1024);
    // Turn 1 and 2 in one daemon process.
    let mut daemon = DaemonProc {
        proc: env.spawn(&["daemon", "start", "--foreground"], false),
    };
    daemon.wait_ready(&env, START).await;
    let mut stream = attach(&env.data_dir, &socket).await;
    let mut frames = turn(&mut stream, FIRST, DONE_PAGED).await;
    {
        let seen = bodies.lock().unwrap().clone();
        assert_eq!(seen.len(), 3, "{frames}");
        assert!(seen[0]["tools"].to_string().contains("ReadToolOutput"));
        let excerpt = tool_message(&seen[1], "c-read");
        assert!(excerpt.starts_with("[output truncated"), "{excerpt}");
        assert!(excerpt.len() < 4096 && !excerpt.contains(&filler(LINES)));
        let page = tool_message(&seen[2], "c-page");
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
    }
    assert_eq!(objects(&env.data_dir, "body"), 1);
    assert_eq!(objects(&env.data_dir, "receipt"), 1);
    frames.push_str(&turn(&mut stream, SECOND, DONE_PAGED).await);
    assert_eq!(bodies.lock().unwrap().len(), 5, "{frames}");

    // Stop and start again: the resumed history still carries the reference.
    drop(stream);
    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
    let mut daemon = DaemonProc {
        proc: env.spawn(&["daemon", "start", "--foreground"], false),
    };
    daemon.wait_ready(&env, START).await;
    let mut stream = attach(&env.data_dir, &socket).await;
    frames.push_str(&turn(&mut stream, THIRD, DONE_PAGED).await);
    {
        let seen = bodies.lock().unwrap().clone();
        assert_eq!(seen.len(), 7, "{frames}");
        let page = tool_message(&seen[6], "c-page");
        assert!(
            page.ends_with(&whole[PAGE_AT..PAGE_AT + PAGE_LEN]),
            "{page}"
        );
    }
    assert_eq!(
        objects(&env.data_dir, "body"),
        1,
        "the object survived the restart"
    );
    drop(stream);
    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
    assert!(
        stub.requests().is_empty(),
        "the Anthropic stub received provider traffic"
    );
}

/// Every distinct reference the saved session files (everything but the private object
/// directories) carry.
fn history_handles(data: &Path) -> std::collections::BTreeSet<String> {
    fn walk(dir: &Path, out: &mut std::collections::BTreeSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_none_or(|n| n != "tool-output") {
                    walk(&path, out);
                }
            } else if let Ok(bytes) = std::fs::read(&path) {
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

/// The daemon is stopped while a turn is held after its oversized `Read` result was
/// published; once a restarted daemon has run the next turn, the store holds exactly the
/// references the saved history carries.
#[tokio::test]
async fn daemon_an_interrupted_turn_leaves_no_object_the_history_does_not_carry_after_the_next_turn()
 {
    const NAME: &str = "daemon_an_interrupted_turn_leaves_no_object_the_history_does_not_carry_after_the_next_turn";
    if !require_landlock(NAME, MIN_ABI) {
        eprintln!("SKIPPED {NAME}: Landlock ABI {MIN_ABI} is unavailable");
        return;
    }
    let fx = Fx::new().await;
    let mut daemon = DaemonProc {
        proc: fx.env.spawn(&["daemon", "start", "--foreground"], false),
    };
    daemon.wait_ready(&fx.env, START).await;
    let mut stream = attach(&fx.env.data_dir, &fx.socket).await;
    write_frame(
        &mut stream,
        &ClientFrame::UserMessage {
            text: HANG.to_owned(),
            images: vec![],
        },
    )
    .await
    .expect("submit the turn");
    let end = tokio::time::Instant::now() + TURN;
    while fx.bodies.lock().unwrap().len() < 2 {
        assert!(
            tokio::time::Instant::now() < end,
            "the provider never saw the follow-up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        objects(&fx.env.data_dir, "body"),
        1,
        "the published object exists"
    );
    drop(stream);
    let stopped = fx.env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    daemon.proc.wait_exit(EXIT).await;

    let mut daemon = DaemonProc {
        proc: fx.env.spawn(&["daemon", "start", "--foreground"], false),
    };
    daemon.wait_ready(&fx.env, START).await;
    let mut stream = attach(&fx.env.data_dir, &fx.socket).await;
    turn(&mut stream, PLAIN, DONE_PLAIN).await;
    let handles = history_handles(&fx.env.data_dir);
    assert_eq!(
        objects(&fx.env.data_dir, "body"),
        handles.len(),
        "objects {handles:?}"
    );
    assert_eq!(
        objects(&fx.env.data_dir, "receipt"),
        handles.len(),
        "receipts {handles:?}"
    );
    drop(stream);
    let stopped = fx.env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
}
