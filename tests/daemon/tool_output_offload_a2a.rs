#![cfg(all(
    unix,
    target_os = "linux",
    feature = "tool-output-offload",
    feature = "sandbox",
    feature = "a2a"
))]
//! Story 23.3r (AC2, peer taint) — a successful peer result that the store then refuses to
//! publish still suppresses the checks, through the real `rustain daemon start --foreground`.
//!
//! A real attached writer sends one turn; the scripted model asks, in one batch, for the
//! advertised `a2a__peer__scan` tool and for a `Bash` command. The peer is a locally controlled
//! loopback A2A server (agent card, `message/send`, `tasks/get`) listed in the workspace's own
//! `.rustain/a2a.json`; it returns benign text over the offload threshold. The store's receipt
//! commit is refused while a named file exists, so the call's projection is a withheld *error*
//! although the peer answered successfully. The operator's real, confined `after_tool` check
//! records each launch in the workspace. Nothing sets the taint by hand: the only inputs are the
//! provider request, the peer's response and one refused storage write.

use std::path::Path;
use std::time::Duration;

use rustain::adapters::daemon::protocol::{ClientFrame, ConnectionTier, DaemonFrame};
use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::common::daemon_proc::{DaemonProc, Env, Reply, Stub};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(90);
const BODY_MARK: &str = "PEER-BODY-MARK-5509";

fn big_text() -> String {
    format!(
        "{BODY_MARK} {}",
        "benign peer summary line with ordinary words\n".repeat(1600)
    )
}

/// A loopback A2A peer whose one skill, `scan`, completes with `big_text`.
async fn peer() -> MockServer {
    let server = MockServer::start().await;
    let card = format!(
        r#"{{"name":"Local Peer","skills":[{{"id":"scan","name":"Scan","description":"Scans"}}],
            "url":"{}/jsonrpc","preferredTransport":"JSONRPC"}}"#,
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path("/.well-known/agent-card.json"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(card, "application/json"))
        .mount(&server)
        .await;
    let task = |state: &str, artifacts: Option<Value>| {
        let mut task = json!({
            "kind": "task",
            "id": "7b3697c9-14e9-451c-ac91-e0871aa9e21a",
            "contextId": "f0f5b3ff-66c6-4017-807d-628323fc14b5",
            "status": {"state": state, "timestamp": "2026-07-18T14:02:19.203950+00:00"},
        });
        if let Some(artifacts) = artifacts {
            task["artifacts"] = artifacts;
        }
        task
    };
    let submitted = task("submitted", None);
    let completed = task(
        "completed",
        Some(json!([{"artifactId": "a1", "name": "summary",
            "parts": [{"kind": "text", "text": big_text()}]}])),
    );
    let echo = |result: Value| {
        move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
        }
    };
    Mock::given(method("POST"))
        .and(path("/jsonrpc"))
        .and(body_string_contains(r#""method":"message/send""#))
        .respond_with(echo(submitted))
        .mount(&server)
        .await;
    let working = task("working", None);
    let polls = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/jsonrpc"))
        .and(body_string_contains(r#""method":"tasks/get""#))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            // The peer's task walks submitted -> working -> completed.
            let result = if polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                working.clone()
            } else {
                completed.clone()
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
        })
        .mount(&server)
        .await;
    server
}

struct Fx {
    stub: Stub,
    env: Env,
    peer: MockServer,
}

impl Fx {
    async fn new() -> Self {
        let stub = Stub::start().await;
        let mut env = Env::new(&stub);
        let peer = peer().await;
        for dir in [".config", ".config/rustain"] {
            let dir = env.home.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            set_mode(&dir, 0o700);
        }
        let hooks = env.home.join(".config/rustain/hooks.toml");
        std::fs::write(
            &hooks,
            format!(
                "[after_tool]\ncommand = \"{}\"\nargs = [\"-c\", \"echo run >> after-runs\"]\nread_paths = [\"/usr\"]\n",
                std::fs::canonicalize("/usr/bin/sh").unwrap().display()
            ),
        )
        .unwrap();
        set_mode(&hooks, 0o600);
        std::fs::create_dir_all(env.workspace.join(".rustain")).unwrap();
        std::fs::write(
            env.workspace.join(".rustain/a2a.json"),
            json!({"agents": {"peer": {"url": peer.uri()}}}).to_string(),
        )
        .unwrap();
        let trace = env.workspace.parent().unwrap().join("trace.log");
        env.set_extra_env("RUSTAIN_TEST_TOOL_TRACE", trace.to_str().unwrap());
        let fault = env.workspace.parent().unwrap().join("receipt.fault");
        env.set_extra_env(
            "RUSTAIN_TEST_OFFLOAD_RECEIPT_FAULT",
            fault.to_str().unwrap(),
        );
        Self { stub, env, peer }
    }

    fn trace(&self) -> Vec<String> {
        std::fs::read_to_string(self.env.workspace.parent().unwrap().join("trace.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn after_runs(&self) -> usize {
        std::fs::read_to_string(self.env.workspace.join("after-runs"))
            .map(|t| t.lines().count())
            .unwrap_or(0)
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn attach(env: &Env) -> tokio::net::UnixStream {
    use rustain::adapters::daemon::protocol::{AttachMode, answer_attach_challenge, read_frame};
    use rustain::adapters::rap::IdentityKeyStore;
    use rustain::infrastructure::paths::workspace_hash;
    let socket = env
        .data_dir
        .join("daemons")
        .join(format!("{}.sock", workspace_hash(&env.workspace)));
    let end = tokio::time::Instant::now() + START;
    let mut stream = loop {
        match tokio::net::UnixStream::connect(&socket).await {
            Ok(stream) => break stream,
            Err(_) if tokio::time::Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("connect to the daemon socket: {error}"),
        }
    };
    let signer = IdentityKeyStore::new(&env.data_dir)
        .load_or_generate()
        .expect("machine identity key");
    {
        let (mut read, mut write) = stream.split();
        answer_attach_challenge(
            &mut read,
            &mut write,
            false,
            ConnectionTier::TrustedLocal,
            &signer,
        )
        .await
        .expect("signed attach");
    }
    match read_frame::<_, DaemonFrame>(&mut stream)
        .await
        .expect("ack")
    {
        Some(DaemonFrame::AttachAck { granted_mode, .. }) => {
            assert_eq!(granted_mode, AttachMode::ReadWrite)
        }
        other => panic!("AttachAck expected, got {other:?}"),
    }
    stream
}

/// Submit `text`, approve every tool request, and read until the turn is settled.
async fn turn(stream: &mut tokio::net::UnixStream, text: &str) {
    use rustain::adapters::daemon::protocol::{read_frame, write_frame};
    write_frame(
        stream,
        &ClientFrame::UserMessage {
            text: text.to_owned(),
            images: vec![],
        },
    )
    .await
    .unwrap();
    let end = tokio::time::Instant::now() + TURN;
    let mut started = false;
    loop {
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        let frame = tokio::time::timeout(left, read_frame::<_, DaemonFrame>(stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for the settled turn"))
            .expect("decode frame")
            .expect("daemon closed the attachment");
        match frame {
            DaemonFrame::ApprovalRequest { request_id, .. } => {
                write_frame(
                    stream,
                    &ClientFrame::ApprovalResponse {
                        request_id,
                        outcome: rustain::domain::models::ApprovalOutcome::Once,
                    },
                )
                .await
                .unwrap();
            }
            DaemonFrame::ActiveTurn {
                generation: Some(_),
            } => started = true,
            DaemonFrame::ActiveTurn { generation: None } if started => return,
            _ => {}
        }
    }
}

fn tool_result(request: &Value, id: &str) -> (String, bool) {
    let block = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        .unwrap_or_else(|| panic!("no tool_result {id} in {request}"));
    let content = block["content"]
        .as_str()
        .map_or_else(|| block["content"].to_string(), str::to_owned);
    (content, block["is_error"].as_bool().unwrap_or(false))
}

/// [AC2] An originally successful peer result that the store refuses to publish (so it
/// projects to a withheld error) launches neither its own after-tool check nor the next
/// call's, while the same check launches for a clean call of the same turn kind.
#[tokio::test(flavor = "multi_thread")]
async fn withheld_successful_peer_result_still_suppresses_hooks() {
    const NAME: &str = "withheld_successful_peer_result_still_suppresses_hooks";
    if !require_landlock(NAME, MIN_ABI) || !require_landlock(NAME, 6) {
        eprintln!("SKIPPED {NAME}: Landlock ABI 6 is unavailable");
        return;
    }
    let fx = Fx::new().await;
    std::fs::write(fx.env.workspace.parent().unwrap().join("receipt.fault"), "").unwrap();
    fx.stub.script(
        0,
        Reply::tool_batch(&[
            (
                "c-peer",
                "a2a__peer__scan",
                &json!({"message": "scan the repository"}),
            ),
            ("c-bash", "Bash", &json!({"command": "echo LATER-CALL"})),
        ]),
    );
    fx.stub.script(1, Reply::text("peer turn done"));
    // A clean turn of the same session: the same check must launch.
    fx.stub.script(
        2,
        Reply::tool_batch(&[("c-clean", "Bash", &json!({"command": "echo CLEAN-CALL"}))]),
    );
    fx.stub.script(3, Reply::text("clean turn done"));
    let mut daemon = DaemonProc {
        proc: fx.env.spawn(&["daemon", "start", "--foreground"], false),
    };
    daemon.wait_ready(&fx.env, START).await;
    // The peer's card was fetched at boot: its skill is an advertised tool.
    let end = tokio::time::Instant::now() + START;
    while fx
        .peer
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .all(|r| r.url.path() != "/.well-known/agent-card.json")
    {
        assert!(
            tokio::time::Instant::now() < end,
            "the peer card was never fetched"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut stream = attach(&fx.env).await;
    turn(
        &mut stream,
        "ask the peer to scan, then run the later command",
    )
    .await;
    let requests = fx.stub.requests();
    assert!(
        requests[0]["tools"].to_string().contains("a2a__peer__scan"),
        "the peer skill is advertised: {}",
        requests[0]["tools"]
    );
    assert_eq!(requests.len(), 2, "{requests:#?}");
    // The original result was a success; the projection is a withheld error.
    let trace = fx.trace();
    let (peer_result, peer_error) = tool_result(&requests[1], "c-peer");
    assert!(
        trace.contains(&"executed c-peer result-ok".to_owned()),
        "{trace:?}: the peer answered with: {}",
        &peer_result[..peer_result.len().min(600)]
    );
    assert!(
        peer_error,
        "the withheld projection is an error: {peer_result}"
    );
    assert!(peer_result.contains("could not be stored"), "{peer_result}");
    assert!(!peer_result.contains(BODY_MARK), "never the peer body");
    let (later, _) = tool_result(&requests[1], "c-bash");
    assert!(
        later.contains("LATER-CALL"),
        "the later call still ran: {later}"
    );
    assert_eq!(
        fx.after_runs(),
        0,
        "no check launched for the peer call or the later call"
    );

    // Control: a clean call of the next turn launches the same check.
    turn(&mut stream, "run one clean command").await;
    assert_eq!(
        fx.after_runs(),
        1,
        "the same check launches on a clean turn"
    );
    drop(stream);
    let _ = fx.env.daemon_stop().await;
    daemon.proc.wait_exit(Duration::from_secs(30)).await;
}
