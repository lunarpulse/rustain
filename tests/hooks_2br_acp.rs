//! Story 23.2b remainder (2br), ACP surface: the real `rustain acp` binary over JSON-RPC, a loopback
//! Ollama fixture, the operator's per-user `hooks.toml` and the real confined runner. A failed
//! assertion of the trusted driver is returned to the agent once and the repair is checked again;
//! `session/cancel` during a check stops its whole tree before the prompt is answered. No wire
//! shape is new: the notices ride the existing `session/update` chunk types.
#![cfg(all(target_os = "linux", feature = "sandbox"))]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "hooks-acp-fixture-model";
const STEP: Duration = Duration::from_secs(60);

fn landlock_ready(test: &str) -> bool {
    rustain::adapters::sandbox::landlock::require_landlock(test, 6)
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn reply(text: &str) -> String {
    format!(
        "{}\n",
        json!({"model": MODEL, "done": true, "done_reason": "stop",
               "message": {"role": "assistant", "content": text},
               "prompt_eval_count": 3, "eval_count": 2})
    )
}

fn write_call(file: &Path, content: &str) -> String {
    format!(
        "{}\n",
        json!({"model": MODEL, "done": true, "done_reason": "tool_calls",
               "message": {"role": "assistant", "content": "", "tool_calls": [{
                   "id": "call-1", "type": "function",
                   "function": {"name": "Write", "arguments":
                       json!({"file_path": file, "content": content}).to_string()}}]},
               "prompt_eval_count": 3, "eval_count": 2})
    )
}

struct Acp {
    _root: tempfile::TempDir,
    home: tempfile::TempDir,
    data: tempfile::TempDir,
    server: MockServer,
    workspace: PathBuf,
    exe: PathBuf,
}

impl Acp {
    async fn new(replies: &[String]) -> Self {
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
        private_dir(&home.path().join("bin"));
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
        for body in replies {
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(body.clone(), "application/x-ndjson"),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        let installed = home.path().join("bin/rustain");
        fs::copy(env!("CARGO_BIN_EXE_rustain"), &installed).unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            _root: root,
            home,
            data,
            server,
            workspace,
            exe: installed,
        }
    }

    fn register(&self, toml: &str) {
        let file = self.home.path().join(".config/rustain/hooks.toml");
        fs::write(&file, toml).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn driver_registration(&self) -> String {
        format!(
            "[on_stop]\ncommand = \"{}\"\nargs = [\"__hook-driver\", \"price-jq\", \"/usr/bin/jq\"]\n\
             read_paths = [\"/usr\"]\nresult_protocol = \"driver-v1\"\n",
            self.exe.display()
        )
    }

    fn spawn(&self) -> Child {
        Command::new(&self.exe)
            .env_clear()
            .env("HOME", self.home.path())
            .env("RUSTAIN_CONFIG_DIR", self._root.path().join("config"))
            .env("RUSTAIN_DATA_DIR", self.data.path())
            .env("RUSTAIN_LOG", "error")
            .env("TZ", "UTC")
            .current_dir(&self.workspace)
            .arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn rustain acp")
    }

    async fn chat_requests(&self) -> Vec<Value> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/chat")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }
}

struct Client {
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    updates: Vec<Value>,
}

impl Client {
    async fn start(child: &mut Child, workspace: &Path) -> (Self, String) {
        let mut client = Self {
            stdin: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            updates: vec![],
        };
        client
            .send(json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"protocolVersion":1,"clientCapabilities":{}}}))
            .await;
        client.response(1).await;
        client
            .send(json!({"jsonrpc":"2.0","id":2,"method":"session/new",
                "params":{"cwd":workspace,"mcpServers":[]}}))
            .await;
        let new = client.response(2).await;
        let session = new["result"]["sessionId"].as_str().unwrap().to_owned();
        (client, session)
    }

    async fn send(&mut self, value: Value) {
        let mut line = serde_json::to_vec(&value).unwrap();
        line.push(b'\n');
        self.stdin.write_all(&line).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    /// Read until the response to `want`, answering every permission request with allow-once and
    /// recording every `session/update`.
    async fn response(&mut self, want: u64) -> Value {
        loop {
            let raw = tokio::time::timeout(STEP, self.lines.next_line())
                .await
                .expect("no ACP frame in time")
                .unwrap()
                .expect("ACP stdout closed");
            let value: Value = serde_json::from_str(&raw).unwrap();
            if value["method"] == "session/request_permission" {
                let option = value["params"]["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|o| o["kind"] == "allow_once")
                    .expect("an allow-once option")["optionId"]
                    .clone();
                self.send(json!({"jsonrpc":"2.0","id":value["id"],
                    "result":{"outcome":{"outcome":"selected","optionId":option}}}))
                    .await;
            } else if value["method"] == "session/update" {
                self.updates.push(value["params"]["update"].clone());
            } else if value["id"] == want && value.get("method").is_none() {
                return value;
            }
        }
    }

    fn text(&self) -> String {
        self.updates
            .iter()
            .filter_map(|u| u["content"]["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn roles(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| {
            (
                m["role"].as_str().unwrap().to_owned(),
                m["content"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_failed_assertion_is_returned_to_the_agent_once_over_acp_and_the_repair_is_checked_again()
{
    if !landlock_ready("acp_hooks_repair") || !Path::new("/usr/bin/jq").exists() {
        return;
    }
    let acp = {
        // The Write target lives in the workspace, which is known only after the fixture exists.
        let a = Acp::new(&[]).await;
        let fix = a.workspace.join("price.jq");
        for body in [
            reply("first try"),
            write_call(&fix, ".price * .qty\n"),
            reply("fixed it"),
        ] {
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/x-ndjson"))
                .up_to_n_times(1)
                .mount(&a.server)
                .await;
        }
        a.register(&a.driver_registration());
        fs::write(&fix, ".price + .qty\n").unwrap();
        a
    };
    let mut child = acp.spawn();
    let (mut client, session) = Client::start(&mut child, &acp.workspace).await;
    client
        .send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session,"prompt":[{"type":"text","text":"fix the price"}]}}))
        .await;
    let done = client.response(3).await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert_eq!(
        fs::read_to_string(acp.workspace.join("price.jq")).unwrap(),
        ".price * .qty\n"
    );
    let requests = acp.chat_requests().await;
    assert_eq!(
        requests.len(),
        3,
        "first try, the one repair, the continuation"
    );
    let repair = roles(&requests[1]);
    let tail = &repair[repair.len() - 2..];
    assert_eq!(tail[0], ("assistant".to_owned(), "first try".to_owned()));
    assert!(
        tail[1]
            .1
            .starts_with("[Untrusted output of the operator's end-of-turn check]")
    );
    assert!(tail[1].1.contains("produced 5") && tail[1].1.len() <= 8 * 1024);
    assert!(
        client.text().contains("asking the agent to repair it once"),
        "the repair is announced on an existing update type: {}",
        client.text()
    );
}

#[tokio::test]
async fn cancelling_the_prompt_during_a_stop_check_stops_its_tree_before_the_prompt_is_answered() {
    if !landlock_ready("acp_hooks_cancel") {
        return;
    }
    let acp = Acp::new(&[reply("the answer")]).await;
    acp.register(&format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", \"sleep 600 & echo $! > child.pid; echo ready > ready.txt; wait\"]\nread_paths = [\"/usr\"]\n",
        fs::canonicalize("/usr/bin/sh").unwrap().display()
    ));
    let mut child = acp.spawn();
    let (mut client, session) = Client::start(&mut child, &acp.workspace).await;
    client
        .send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session,"prompt":[{"type":"text","text":"answer"}]}}))
        .await;
    let pid_file = acp.workspace.join("child.pid");
    let mut descendant = 0;
    for _ in 0..3000 {
        if let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<i32>()
            && acp.workspace.join("ready.txt").exists()
        {
            descendant = pid;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(descendant > 0, "the check started");
    client
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
        .await;
    let done = client.response(3).await;
    assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
    // SAFETY: signal 0 only probes for existence.
    assert!(
        unsafe { libc::kill(descendant, 0) } != 0,
        "the descendant must be gone when the cancelled prompt is answered"
    );
}

fn phase(name: &str, script: &str) -> String {
    format!(
        "[{name}]\ncommand = \"{}\"\nargs = [\"-c\", {script:?}]\nread_paths = [\"/usr\"]\n",
        fs::canonicalize("/usr/bin/sh").unwrap().display()
    )
}

async fn one_prompt(acp: &Acp, text: &str) -> (Value, Client) {
    let mut child = acp.spawn();
    let (mut client, session) = Client::start(&mut child, &acp.workspace).await;
    client
        .send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":session,"prompt":[{"type":"text","text":text}]}}))
        .await;
    let done = client.response(3).await;
    (done, client)
}

#[tokio::test]
async fn a_before_check_blocks_an_approved_call_and_an_after_check_failure_is_only_reported_over_acp()
 {
    if !landlock_ready("acp_hooks_tool_phases") {
        return;
    }
    // Blocked: the client approves the call (approval and check are independent); the check refuses it.
    let acp = Acp::new(&[]).await;
    let target = acp.workspace.join("effect.txt");
    for body in [write_call(&target, "x"), reply("done")] {
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/x-ndjson"))
            .up_to_n_times(1)
            .mount(&acp.server)
            .await;
    }
    acp.register(&format!(
        "{}{}",
        phase("before_tool", "echo b >> before.log; exit 3"),
        phase("after_tool", "echo a >> after.log")
    ));
    let (done, _client) = one_prompt(&acp, "write it").await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert!(!target.exists(), "a blocked call has no effect");
    assert!(
        !acp.workspace.join("after.log").exists(),
        "no after-check for a blocked call"
    );
    assert_eq!(
        fs::read_to_string(acp.workspace.join("before.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // Reported: the call runs, its result is untouched, the report is a notice update.
    let acp = Acp::new(&[]).await;
    let target = acp.workspace.join("effect.txt");
    for body in [write_call(&target, "x"), reply("done")] {
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/x-ndjson"))
            .up_to_n_times(1)
            .mount(&acp.server)
            .await;
    }
    acp.register(&phase("after_tool", "echo oops >&2; exit 5"));
    let (done, client) = one_prompt(&acp, "write it").await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "x");
    assert!(
        client
            .text()
            .contains("Hook: the after-tool check for Write did not pass"),
        "{}",
        client.text()
    );
}

#[tokio::test]
async fn an_end_of_turn_check_that_fails_is_a_refusal_not_an_end_turn_and_is_not_repaired_over_acp()
{
    if !landlock_ready("acp_hooks_stop_fails") {
        return;
    }
    let acp = Acp::new(&[reply("the answer"), reply("never asked")]).await;
    acp.register(&phase("on_stop", "echo red >&2; exit 3"));
    let (done, client) = one_prompt(&acp, "answer").await;
    assert_eq!(done["result"]["stopReason"], "refusal", "{done}");
    assert!(
        client.text().contains("end-of-turn check did not pass"),
        "{}",
        client.text()
    );
    assert_eq!(
        acp.chat_requests().await.len(),
        1,
        "a generic command is never repaired"
    );
}
