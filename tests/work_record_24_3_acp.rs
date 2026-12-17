//! Story 24.3, ACP surface: the real `rustain acp` binary over JSON-RPC and a loopback Ollama
//! fixture; one prompt leaves one work record naming the ACP surface.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rustain::domain::models::work_record as wr;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "work-record-acp-model";

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn record_files(data: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "work-record") {
                    out.extend(
                        fs::read_dir(&path)
                            .unwrap()
                            .flatten()
                            .map(|e| e.path())
                            .filter(|p| p.extension().is_some_and(|x| x == "jsonl")),
                    );
                } else {
                    walk(&path, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(data, &mut out);
    out
}

/// One real `rustain acp` prompt: the prompt's answer, every update the client was sent, and the
/// private data root the record went to. `quota` is the test-instrumentation record quota.
struct AcpRun {
    done: Value,
    updates: Vec<Value>,
    data: tempfile::TempDir,
}

async fn acp_prompt(quota: Option<u64>) -> AcpRun {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = tempfile::tempdir_in(env!("HOME")).unwrap();
    let data = tempfile::tempdir_in(env!("HOME")).unwrap();
    let server = MockServer::start().await;
    for dir in ["workspace", "config"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    let workspace = fs::canonicalize(root.path().join("workspace")).unwrap();
    private_dir(&home.path().join(".config"));
    private_dir(&home.path().join(".config/rustain"));
    fs::write(
        root.path().join("config/config.toml"),
        format!(
            "model = {MODEL:?}\n[provider.ollama]\nprovider_id = \"ollama\"\nmodel_id = {MODEL:?}\n\
             api_key_env = \"\"\nsupports_tools = true\ndiscover_models = false\nbase_url = {:?}\n",
            server.uri()
        ),
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .mount(&server)
        .await;
    let reply = format!(
        "{}\n",
        json!({"model": MODEL, "done": true, "done_reason": "stop",
               "message": {"role": "assistant", "content": "acp answer"},
               "prompt_eval_count": 3, "eval_count": 2})
    );
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(reply, "application/x-ndjson"))
        .mount(&server)
        .await;
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustain"));
    command
        .env_clear()
        .env("HOME", home.path())
        .env("RUSTAIN_CONFIG_DIR", root.path().join("config"))
        .env("RUSTAIN_DATA_DIR", data.path())
        .env("RUSTAIN_LOG", "error")
        .env("TZ", "UTC");
    if let Some(quota) = quota {
        command.env("RUSTAIN_TEST_WORK_RECORD_QUOTA_BYTES", quota.to_string());
    }
    let mut child = command
        .current_dir(&workspace)
        .arg("acp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn rustain acp");
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    async fn send(stdin: &mut tokio::process::ChildStdin, value: Value) {
        let mut line = serde_json::to_vec(&value).unwrap();
        line.push(b'\n');
        stdin.write_all(&line).await.unwrap();
        stdin.flush().await.unwrap();
    }
    async fn response(
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        want: u64,
        others: &mut Vec<Value>,
    ) -> Value {
        loop {
            let raw = tokio::time::timeout(Duration::from_secs(60), lines.next_line())
                .await
                .expect("no ACP frame in time")
                .unwrap()
                .expect("ACP stdout closed");
            let value: Value = serde_json::from_str(&raw).unwrap();
            if value["id"] == want && value.get("method").is_none() {
                return value;
            }
            others.push(value);
        }
    }
    let mut updates = Vec::new();
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize",
               "params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    response(&mut lines, 1, &mut updates).await;
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new",
               "params":{"cwd":workspace,"mcpServers":[]}}),
    )
    .await;
    let session = response(&mut lines, 2, &mut updates).await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    updates.clear();
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
               "params":{"sessionId":session,"prompt":[{"type":"text","text":"say it"}]}}),
    )
    .await;
    let done = response(&mut lines, 3, &mut updates).await;
    AcpRun {
        done,
        updates,
        data,
    }
}

#[tokio::test]
async fn an_acp_prompt_leaves_one_begin_and_one_end() {
    let run = acp_prompt(None).await;
    let (done, data) = (&run.done, run.data.path());
    assert_eq!(done["result"]["stopReason"], json!("end_turn"), "{done}");
    // The record is read at the moment the prompt answer arrived, with no waiting: the final
    // completion is published only once `end` is durable.
    let files = record_files(data);
    assert_eq!(files.len(), 1, "{files:?}");
    let record = wr::read(&fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(record.frames.first().map(|f| f.body.kind()), Some("begin"));
    assert_eq!(record.frames.last().map(|f| f.body.kind()), Some("end"));
    assert_eq!(record.begin().unwrap().agent.surface, wr::Surface::Acp);
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
    assert_eq!(record_files(data).len(), 1);
    assert_eq!(notices(&run.updates), 0, "a healthy record says nothing");
}

/// The notice texts among the updates the ACP client was sent.
fn notices(updates: &[Value]) -> usize {
    updates
        .iter()
        .filter(|u| u.to_string().contains(wr::NOTICE_PREFIX))
        .count()
}

/// A record that cannot be written (the session quota leaves no room for it, or only for its
/// `begin`) never fails the prompt: the stop reason stays `end_turn`, the client is told once, and
/// the `end` that is written names the gap.
#[cfg(feature = "test-instrumentation")]
#[tokio::test]
async fn an_acp_prompt_whose_record_cannot_be_written_still_ends_normally() {
    let healthy = acp_prompt(None).await;
    let files = record_files(healthy.data.path());
    let first = fs::read(&files[0]).unwrap();
    let begin_len = first.iter().position(|b| *b == b'\n').unwrap() as u64 + 1;
    // No room for even a begin: unrecorded, one notice.
    let none = acp_prompt(Some(100)).await;
    assert_eq!(
        none.done["result"]["stopReason"],
        json!("end_turn"),
        "{}",
        none.done
    );
    assert_eq!(notices(&none.updates), 1, "{:?}", none.updates);
    assert!(record_files(none.data.path()).is_empty());
    // Room for `begin` and the reserved `end` only: the cost frame is refused.
    let capped = acp_prompt(Some(begin_len + wr::TERMINAL_RESERVE_BYTES + 64)).await;
    assert_eq!(
        capped.done["result"]["stopReason"],
        json!("end_turn"),
        "{}",
        capped.done
    );
    assert_eq!(notices(&capped.updates), 1, "{:?}", capped.updates);
    let files = record_files(capped.data.path());
    assert_eq!(files.len(), 1);
    let record = wr::read(&fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
    let end = record.end().unwrap();
    assert!(!end.complete);
    assert_eq!(end.gaps, vec![wr::Gap::Capped]);
}
