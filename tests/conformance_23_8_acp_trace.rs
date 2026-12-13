//! Story 23.8 W1 (ACP leg): `rustain --record-local-traces acp` records one
//! provider span for a direct `session/prompt`; the same run without the flag
//! records usage only.
//!
//! The real `rustain` binary is the system under test: genuine newline-delimited
//! JSON-RPC over its stdin/stdout (`initialize` → `session/new` →
//! `session/prompt`) against a loopback Ollama fixture that serves one scripted
//! `/api/chat` reply (`prompt_eval_count` 7, `eval_count` 2). Nothing here
//! constructs a grant, a span or a recorder; every span asserted is a line the
//! child process wrote. Waits are bounded reads of real protocol output, child
//! exit and the fixture's own transcript — no fixed sleeps. The launch flag
//! precedes the subcommand; the same flag after `acp` is the no-grant control
//! (rejected before any provider traffic).

#![cfg(unix)]

#[path = "common/store_report.rs"]
mod store_report;
use store_report::store_report;
#[path = "common/data_root_parent.rs"]
pub(crate) mod data_root_parent;

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdout, Command};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "acp-trace-fixture-model";
const PROMPT: &str = "ACP-TRACE-PROMPT-SENTINEL-238";
const REPLY: &str = "ACP-TRACE-REPLY-SENTINEL-238";
const CREDENTIAL: &str = "acp-trace-credential-sentinel-238";
const STEP: Duration = Duration::from_secs(30);
const SPAN_NAME: &str = "rustain.provider.stream_completion";

const INITIALIZE: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{}}}";

/// Everything observable from one `rustain [--record-local-traces] acp` run.
struct AcpRun {
    // Keep the fixture directories and server alive for inspection.
    _root: tempfile::TempDir,
    data: tempfile::TempDir,
    workspace: PathBuf,
    server: MockServer,
    stdout: Vec<String>,
    stderr: String,
    before_ns: u128,
    after_ns: u128,
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn request_line(value: Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(&value).unwrap();
    line.push(b'\n');
    line
}

async fn read_response(
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    want: u64,
    sink: &mut Vec<String>,
) -> Value {
    loop {
        let next = tokio::time::timeout(STEP, lines.next_line())
            .await
            .unwrap_or_else(|_| panic!("no ACP response for id {want} within {STEP:?}: {sink:?}"))
            .expect("read ACP stdout");
        let Some(raw) = next else {
            panic!("ACP stdout closed before the response for id {want}: {sink:?}");
        };
        sink.push(raw.clone());
        if let Ok(value) = serde_json::from_str::<Value>(&raw)
            && value["id"] == want
            && value.get("method").is_none()
            && (value.get("result").is_some() || value.get("error").is_some())
        {
            return value;
        }
    }
}

impl AcpRun {
    async fn new_fixture() -> (tempfile::TempDir, tempfile::TempDir, MockServer, PathBuf) {
        // Outside the system temp dir and outside the data dir (Story 23.1).
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let data = tempfile::tempdir_in(data_root_parent::data_root_parent()).unwrap();
        let server = MockServer::start().await;
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let workspace = fs::canonicalize(root.path().join("workspace")).unwrap();
        let data_path = fs::canonicalize(data.path()).unwrap();
        assert!(!data_path.starts_with(&workspace) && !workspace.starts_with(&data_path));
        let config = format!(
            "model = {MODEL:?}\n[provider.ollama]\nprovider_id = \"ollama\"\n\
             model_id = {MODEL:?}\napi_key_env = \"\"\nsupports_tools = true\n\
             discover_models = false\nbase_url = {:?}\n",
            server.uri(),
        );
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"models": [], "data": []})),
            )
            .mount(&server)
            .await;
        // One scripted chat reply; a second POST would 404 and stay in the
        // transcript, where the request-count assertion sees it.
        let reply = format!(
            "{}\n",
            json!({
                "model": MODEL, "done": true, "done_reason": "stop",
                "message": {"role": "assistant", "content": REPLY},
                "prompt_eval_count": 7, "eval_count": 2,
            })
        );
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(reply, "application/x-ndjson"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        (root, data, server, workspace)
    }

    /// Drive one real ACP exchange; `record` places the launch flag before the
    /// subcommand.
    async fn run(record: bool) -> Self {
        let (root, data, server, workspace) = Self::new_fixture().await;
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustain"));
        command.env_clear();
        command
            .env("HOME", root.path().join("home"))
            .env("RUSTAIN_CONFIG_DIR", {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = root.path().join("config");
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            })
            .env("RUSTAIN_DATA_DIR", data.path())
            .env("RUSTAIN_LOG", "error")
            .env("TZ", "UTC")
            // Not read by the product: a sentinel that must never surface.
            .env("ACP_TRACE_CREDENTIAL", CREDENTIAL)
            .current_dir(&workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if record {
            command.arg("--record-local-traces");
        }
        command.arg("acp");

        let before_ns = now_ns();
        let mut child = command.spawn().expect("spawn `rustain acp`");
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stderr_pipe = child.stderr.take().unwrap();
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        let mut stdout = Vec::new();

        stdin.write_all(INITIALIZE.as_bytes()).await.unwrap();
        stdin.write_all(b"\n").await.unwrap();
        stdin.flush().await.unwrap();
        let init = read_response(&mut lines, 1, &mut stdout).await;
        assert_eq!(init["result"]["protocolVersion"], 1, "{init}");

        let new = request_line(json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": workspace, "mcpServers": []},
        }));
        stdin.write_all(&new).await.unwrap();
        stdin.flush().await.unwrap();
        let new = read_response(&mut lines, 2, &mut stdout).await;
        let session_id = new["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new gave no sessionId: {new}"))
            .to_owned();

        let prompt = request_line(json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": PROMPT}],
            },
        }));
        stdin.write_all(&prompt).await.unwrap();
        stdin.flush().await.unwrap();
        let done = read_response(&mut lines, 3, &mut stdout).await;
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");

        // Genuine terminal evidence: EOF on stdin ends the server; drain what it
        // still prints, then reap it, each step bounded.
        drop(stdin);
        while let Some(raw) = tokio::time::timeout(STEP, lines.next_line())
            .await
            .expect("ACP stdout did not close after stdin EOF")
            .expect("read ACP stdout")
        {
            stdout.push(raw);
        }
        let status = tokio::time::timeout(STEP, child.wait())
            .await
            .expect("ACP child did not exit after stdin EOF")
            .expect("wait for ACP child");
        assert!(
            status.code().is_some(),
            "ACP child died on a signal: {status:?}"
        );
        let stderr = stderr_task.await.unwrap();
        Self {
            _root: root,
            data,
            workspace,
            server,
            stdout,
            stderr,
            before_ns,
            after_ns: now_ns(),
        }
    }

    fn data_entries(&self) -> BTreeSet<String> {
        fs::read_dir(self.data.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Exactly one session file in `<data>/<dir>`; returns its name and rows.
    fn only_jsonl(&self, dir: &str) -> (String, Vec<Value>, String) {
        let dir = self.data.path().join(dir);
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap_or_else(|e| {
                panic!("{}: {e}\n{}", dir.display(), store_report(self.data.path()))
            })
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            files.len(),
            1,
            "one session file in {}: {files:?}\n{}",
            dir.display(),
            store_report(self.data.path())
        );
        let file = files.remove(0);
        assert_eq!(file.extension().and_then(|e| e.to_str()), Some("jsonl"));
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.ends_with('\n'), "final LF: {}", file.display());
        let rows = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL row"))
            .collect();
        let name = file.file_name().unwrap().to_str().unwrap().to_owned();
        (name, rows, text)
    }

    async fn assert_one_admitted_provider_call(&self) {
        let requests = self.server.received_requests().await.unwrap();
        let mut chats = 0;
        for request in &requests {
            match (request.method.as_str(), request.url.path()) {
                ("GET", "/api/tags") => {}
                ("POST", "/api/chat") => {
                    chats += 1;
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(body["model"], MODEL, "{body}");
                }
                other => panic!("unexpected provider request {other:?}"),
            }
        }
        assert_eq!(chats, 1, "exactly one chat POST: {requests:?}");
    }

    /// JSON-RPC stdout is exactly protocol traffic: every line is a JSON-RPC
    /// 2.0 message, none is an error response, and no recording warning shares
    /// the transport.
    fn assert_stdout_is_clean_protocol(&self) {
        for raw in &self.stdout {
            let value: Value = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("non-JSON line on ACP stdout ({e}): {raw}"));
            assert_eq!(value["jsonrpc"], "2.0", "{raw}");
            assert!(
                value.get("error").is_none(),
                "JSON-RPC error on stdout: {raw}"
            );
            let lower = raw.to_ascii_lowercase();
            assert!(
                !lower.contains("record-local-traces") && !lower.contains("local trace"),
                "recording notice on ACP stdout: {raw}"
            );
        }
    }

    fn stderr_notice_lines(&self) -> usize {
        self.stderr
            .lines()
            .filter(|line| {
                let lower = line.to_ascii_lowercase();
                lower.contains("trace") || lower.contains("record")
            })
            .count()
    }
}

fn assert_hex(value: &Value, len: usize) {
    let text = value
        .as_str()
        .unwrap_or_else(|| panic!("hex string: {value}"));
    assert_eq!(text.len(), len, "{text}");
    assert!(
        text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "lower-case hex: {text}"
    );
    assert!(text.bytes().any(|b| b != b'0'), "nonzero id: {text}");
}

fn decimal_ns(value: &Value) -> u128 {
    let text = value
        .as_str()
        .unwrap_or_else(|| panic!("decimal string: {value}"));
    assert!(
        !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text == "0" || !text.starts_with('0')),
        "canonical unsigned decimal: {text}"
    );
    text.parse::<u64>().expect("fits u64").into()
}

fn assert_omits(label: &str, haystack: &str, sentinels: &[&str]) {
    for sentinel in sentinels {
        assert!(
            !haystack.contains(sentinel),
            "{label} leaked `{sentinel}`:\n{haystack}"
        );
    }
}

fn sentinels(run: &AcpRun) -> Vec<String> {
    vec![
        PROMPT.to_owned(),
        REPLY.to_owned(),
        CREDENTIAL.to_owned(),
        MODEL.to_owned(),
        "ollama".to_owned(),
        run.server.uri(),
        run.server.address().to_string(),
        run.workspace.to_string_lossy().into_owned(),
        run.data.path().to_string_lossy().into_owned(),
    ]
}

/// W1 (ACP): the flagged direct prompt records exactly one span; the unflagged
/// run records none, and the two runs agree on provider traffic, usage and
/// protocol output.
#[tokio::test]
async fn w1_acp_direct_prompt_records_one_span_only_when_flagged() {
    let off = AcpRun::run(false).await;
    let on = AcpRun::run(true).await;

    // Provider traffic and protocol cleanliness are identical either way.
    for run in [&off, &on] {
        run.assert_one_admitted_provider_call().await;
        run.assert_stdout_is_clean_protocol();
        let all = format!("{}\n{}", run.stdout.join("\n"), run.stderr);
        assert_omits("ACP stdout/stderr", &all, &[CREDENTIAL]);
    }
    assert_eq!(off.stderr_notice_lines(), 0, "stderr: {}", off.stderr);
    assert!(
        on.stderr_notice_lines() <= 1,
        "at most one static recording notice: {}",
        on.stderr
    );
    assert!(
        !on.stdout
            .iter()
            .chain(&off.stdout)
            .any(|l| l.contains("traceId")),
        "span fields never ride ACP stdout"
    );

    // Usage: one row in both runs, same measurements, observed 7/2.
    let (off_usage_name, off_usage, _) = off.only_jsonl("usage");
    let (on_usage_name, on_usage, on_usage_text) = on.only_jsonl("usage");
    assert_eq!((off_usage.len(), on_usage.len()), (1, 1));
    for row in [&off_usage[0], &on_usage[0]] {
        assert_eq!(row["provenance"], "observed", "{row}");
        assert_eq!(row["usage"]["tokensIn"], 7, "{row}");
        assert_eq!(row["usage"]["tokensOut"], 2, "{row}");
    }
    for key in ["usage", "provenance", "providerId", "model", "tier"] {
        assert_eq!(off_usage[0][key], on_usage[0][key], "usage `{key}` differs");
    }
    assert!(off_usage_name.starts_with("acp-") && on_usage_name.starts_with("acp-"));

    // Disabled: no trace path of any kind; enabled adds only `traces`.
    assert!(
        !off.data.path().join("traces").exists(),
        "unflagged run created a trace path: {:?}",
        off.data_entries()
    );
    let added: Vec<_> = on
        .data_entries()
        .difference(&off.data_entries())
        .cloned()
        .collect();
    assert_eq!(
        added,
        ["traces"],
        "enabled run adds only the trace dir\n{}",
        store_report(on.data.path())
    );

    // Enabled: one private span file keyed like the ledger row.
    let trace_dir = on.data.path().join("traces");
    assert_eq!(
        fs::metadata(&trace_dir)
            .unwrap_or_else(|e| panic!(
                "{}: {e}\n{}",
                trace_dir.display(),
                store_report(on.data.path())
            ))
            .permissions()
            .mode()
            & 0o7777,
        0o700,
        "trace dir mode\n{}",
        store_report(on.data.path())
    );
    let (trace_name, spans, trace_text) = on.only_jsonl("traces");
    assert_eq!(
        trace_name, on_usage_name,
        "trace file keyed by the ledger key"
    );
    assert_eq!(
        fs::metadata(trace_dir.join(&trace_name))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600,
        "trace file mode\n{}",
        store_report(on.data.path())
    );
    assert_eq!(
        spans.len(),
        1,
        "one admitted provider call, one span: {trace_text}\n{}",
        store_report(on.data.path())
    );
    assert_eq!(trace_text.lines().count(), 1);

    let span = spans[0].as_object().unwrap();
    let keys: BTreeSet<&str> = span.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "endUnixNano",
            "name",
            "outcome",
            "spanId",
            "startUnixNano",
            "traceId",
            "v",
        ]),
        "exact ProviderSpan shape: {trace_text}"
    );
    assert_eq!(span["v"], 1);
    assert_eq!(span["name"], SPAN_NAME);
    assert_hex(&span["traceId"], 32);
    assert_hex(&span["spanId"], 16);
    assert_eq!(span["outcome"], "ok");
    let (start, end) = (
        decimal_ns(&span["startUnixNano"]),
        decimal_ns(&span["endUnixNano"]),
    );
    assert!(start > 0 && end >= start, "{start}..{end}");
    assert!(
        start >= on.before_ns && end <= on.after_ns + 1_000_000_000,
        "span lies inside this run: {start}..{end} vs {}..{}",
        on.before_ns,
        on.after_ns
    );
    // Units: the span is in nanoseconds, the ledger row in milliseconds. Compare
    // at millisecond granularity (floor of the span end), and keep the ledger
    // stamp inside this run's own window (ceiling of the run's end).
    let ledger_ms = u128::try_from(on_usage[0]["timestampMs"].as_i64().unwrap()).unwrap();
    let end_ms = end / 1_000_000;
    assert!(
        end_ms <= ledger_ms,
        "span end {end_ms}ms after ledger row {ledger_ms}ms"
    );
    assert!(
        ledger_ms >= on.before_ns / 1_000_000 && ledger_ms <= on.after_ns.div_ceil(1_000_000),
        "ledger row {ledger_ms}ms outside this run"
    );

    // Content and credentials never reach the span file; the usage file keeps
    // only its existing (model-bearing) shape and never prompt, reply or secret.
    let spans_sentinels = sentinels(&on);
    let refs: Vec<&str> = spans_sentinels.iter().map(String::as_str).collect();
    assert_omits("trace file", &trace_text, &refs);
    assert_omits("usage file", &on_usage_text, &[PROMPT, REPLY, CREDENTIAL]);
}

/// No-grant control: the launch flag belongs before the subcommand. After `acp`
/// it is refused before any provider traffic or state, so the flag has no other
/// route to a grant.
#[tokio::test]
async fn w1_acp_flag_after_the_subcommand_is_refused_without_traffic() {
    let (root, data, server, workspace) = AcpRun::new_fixture().await;
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustain"));
    command
        .env_clear()
        .env("HOME", root.path().join("home"))
        .env("RUSTAIN_CONFIG_DIR", {
            // An explicitly named config directory must exist and hold a config.toml.
            let __dir = root.path().join("config");
            std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
            if !__dir.join("config.toml").exists() {
                std::fs::write(__dir.join("config.toml"), "").unwrap();
            }
            __dir
        })
        .env("RUSTAIN_DATA_DIR", data.path())
        .env("TZ", "UTC")
        .current_dir(&workspace)
        .args(["acp", "--record-local-traces"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(STEP, command.output())
        .await
        .expect("refused launch did not exit")
        .expect("launch rustain");
    assert_eq!(
        output.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty(), "no protocol output on refusal");
    let requests = server.received_requests().await.unwrap();
    assert!(requests.is_empty(), "no provider traffic: {requests:?}");
    assert!(
        !Path::new(data.path()).join("traces").exists(),
        "refused launch created a trace path"
    );
}
