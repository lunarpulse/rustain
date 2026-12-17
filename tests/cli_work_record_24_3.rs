//! Story 24.3 black-box witnesses: the real `rustain` binary writes a task's work record on
//! `ask`, and `rustain session work-record` reads it back. A loopback provider stands in for the
//! model; the data root is a private temp tree.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use rustain::domain::models::work_record as wr;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "work-record-fixture-model";
const SENTINEL: &str = "PROMPT-SENTINEL-4b1f09-never-recorded";

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn reply(text: &str) -> String {
    format!(
        "{}\n",
        json!({
            "model": MODEL, "done": true, "done_reason": "stop",
            "message": {"role": "assistant", "content": text},
            "prompt_eval_count": 3, "eval_count": 2,
        })
    )
}

struct Rustain {
    root: tempfile::TempDir,
    home: tempfile::TempDir,
    server: MockServer,
    workspace: PathBuf,
}

impl Rustain {
    async fn new(replies: &[&str], extra_config: &str) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = tempfile::tempdir_in(env!("HOME")).unwrap();
        let server = MockServer::start().await;
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(root.path().join("config")).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        private_dir(&home.path().join(".config"));
        private_dir(&home.path().join(".config/rustain"));
        private_dir(&home.path().join("data"));
        let config = format!(
            "model = {MODEL:?}\n[provider.ollama]\nprovider_id = \"ollama\"\nmodel_id = {MODEL:?}\n\
             api_key_env = \"\"\nsupports_tools = true\ndiscover_models = false\n\
             base_url = {:?}\n{extra_config}",
            server.uri()
        );
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
            .mount(&server)
            .await;
        for text in replies {
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(reply(text), "application/x-ndjson"),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        Self {
            root,
            home,
            server,
            workspace,
        }
    }

    fn data(&self) -> PathBuf {
        self.home.path().join("data")
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"));
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env("RUSTAIN_CONFIG_DIR", self.root.path().join("config"))
            .env("RUSTAIN_DATA_DIR", self.data())
            .env("TZ", "UTC")
            .current_dir(&self.workspace)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        tokio::time::timeout(Duration::from_secs(90), self.command(args).output())
            .await
            .expect("rustain did not exit")
            .expect("launch rustain")
    }

    /// A first `ask`: the session id is minted by rustain, found by its record directory.
    async fn ask_new(&self) -> (Output, String) {
        let output = self
            .run(&["ask", &format!("Say the word {SENTINEL}")])
            .await;
        let session = any_session(&self.data());
        (output, session)
    }

    /// A further `ask` in the same session.
    async fn ask_in(&self, session: &str) -> Output {
        self.run(&[
            "--session",
            session,
            "ask",
            &format!("Say the word {SENTINEL}"),
        ])
        .await
    }
}

/// The id of the one session under `data`: a flat transcript, a directory session, or a session
/// that only has a work record so far.
fn any_session(data: &Path) -> String {
    fn walk(dir: &Path, out: &mut Vec<String>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if name == "work-record" || path.join("conversation.json").exists() {
                    if let Some(id) = path
                        .parent()
                        .filter(|_| name == "work-record")
                        .and_then(Path::file_name)
                    {
                        out.push(id.to_string_lossy().into_owned());
                    } else if name != "work-record" {
                        out.push(name);
                    }
                } else if !name.starts_with('.') {
                    walk(&path, out);
                }
            } else if let Some(id) = name.strip_suffix(".meta.json") {
                out.push(id.to_owned());
            }
        }
    }
    let mut ids = Vec::new();
    walk(data, &mut ids);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 1, "one session: {ids:?}");
    ids.remove(0)
}

/// Any record file under `data`.
fn first_record(data: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path) -> Option<PathBuf> {
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if path.file_name().is_some_and(|n| n == "work-record") {
                    if let Some(file) = fs::read_dir(&path)
                        .ok()?
                        .flatten()
                        .find(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                    {
                        return Some(file.path());
                    }
                } else if let Some(found) = walk(&path) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(data)
}

/// Every `work-record` directory of `session` under `data`.
fn record_dirs(data: &Path, session: &str) -> Vec<PathBuf> {
    fn walk(dir: &Path, session: &str, out: &mut Vec<PathBuf>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if path.file_name().is_some_and(|n| n == "work-record")
                    && path
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|n| n == session)
                {
                    out.push(path);
                } else {
                    walk(&path, session, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(data, session, &mut out);
    out
}

fn record_files(data: &Path, session: &str) -> Vec<PathBuf> {
    record_dirs(data, session)
        .iter()
        .flat_map(|dir| {
            fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        })
        .collect()
}

fn read_record(file: &Path) -> wr::Record {
    wr::read(&fs::read(file).unwrap()).expect("a readable record")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[tokio::test]
async fn an_ask_turn_leaves_one_begin_and_one_end() {
    let rustain = Rustain::new(&["the word"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let files = record_files(&rustain.data(), &session);
    assert_eq!(
        files.len(),
        1,
        "exactly one record for the one turn: {files:?}"
    );
    let record = read_record(&files[0]);
    let kinds: Vec<_> = record.frames.iter().map(|f| f.body.kind()).collect();
    assert_eq!(kinds.first(), Some(&"begin"));
    assert_eq!(kinds.last(), Some(&"end"));
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == "begin" || **k == "end")
            .count(),
        2
    );
    let begin = record.begin().unwrap();
    assert_eq!(begin.agent.surface, wr::Surface::Ask);
    assert_eq!(begin.model.model, MODEL);
    assert_eq!(
        begin.hooks,
        wr::HooksState::NotInstalled,
        "no hook runner on this host"
    );
    assert!(begin.authority.is_none(), "no capability token is invented");
    let end = record.end().unwrap();
    assert_eq!(end.outcome, wr::EndOutcome::Completed);
    assert!(end.complete, "{end:?}");
    assert_eq!(end.totals.calls, 1);
    assert_eq!(
        (end.totals.tokens_in, end.totals.tokens_out),
        (3, 2),
        "the usage row of the one provider call"
    );
    // The file is owner-only, and nothing the user said reached the data root's records.
    let mode = fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(
        !fs::read(&files[0])
            .unwrap()
            .windows(SENTINEL.len())
            .any(|w| w == SENTINEL.as_bytes()),
        "the prompt reached the record"
    );
}

#[tokio::test]
async fn a_killed_ask_leaves_an_open_record() {
    let rustain = Rustain::new(&[], "").await;
    // The model never answers: the task has begun, and the process is killed mid-task.
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(120)))
        .mount(&rustain.server)
        .await;
    let mut command = rustain.command(&["ask", "hello"]);
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let file = loop {
        if let Some(file) = first_record(&rustain.data()) {
            // `begin` is durable before the request: wait for the request to be in flight.
            if rustain
                .server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| r.method.as_str() == "POST")
            {
                break file;
            }
        }
        assert!(std::time::Instant::now() < deadline, "the task never began");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    child.kill().await.unwrap();
    let record = read_record(&file);
    assert_eq!(
        record.status,
        wr::Status::Open,
        "a dead process leaves no `end`"
    );
    assert_eq!(record.frames.first().map(|f| f.body.kind()), Some("begin"));
    assert!(record.end().is_none());
}

#[tokio::test]
async fn recording_is_on_by_default_and_only_an_operator_layer_turns_it_off() {
    // A workspace file asking for it off is ignored.
    let on = Rustain::new(&["one"], "").await;
    private_dir(&on.workspace.join(".rustain"));
    fs::write(
        on.workspace.join(".rustain/config.toml"),
        "[work_record]\nenabled = false\n",
    )
    .unwrap();
    let (output, session) = on.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(record_files(&on.data(), &session).len(), 1);
    // The operator's own layer can turn it off.
    let off = Rustain::new(&["two"], "[work_record]\nenabled = false\n").await;
    let output = off.run(&["ask", "hello"]).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let session = any_session(&off.data());
    assert!(record_files(&off.data(), &session).is_empty());
    let shown = off.run(&["session", "work-record", &session]).await;
    assert_eq!(shown.status.code(), Some(0), "{}", text(&shown));
    assert!(text(&shown).contains("none recorded"), "{}", text(&shown));
}

#[tokio::test]
async fn lists_tasks_and_shows_one_as_json() {
    let rustain = Rustain::new(&["first", "second"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let output = rustain.ask_in(&session).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let listed = rustain
        .run(&["session", "work-record", &session, "--json"])
        .await;
    assert_eq!(listed.status.code(), Some(0), "{}", text(&listed));
    let doc: Value = serde_json::from_slice(&listed.stdout).expect("JSON on stdout");
    assert_eq!(doc["recorded"], json!(true));
    let tasks = doc["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    for task in tasks {
        assert_eq!(task["status"], json!("completed"));
        assert_eq!(task["surface"], json!("ask"));
        assert_eq!(task["model"], json!(MODEL));
        assert_eq!(task["complete"], json!(true));
        assert_eq!(task["signature"], json!("unsigned"));
    }
    let id = tasks[0]["task"].as_str().unwrap();
    let shown = rustain
        .run(&["session", "work-record", &session, "--task", id, "--json"])
        .await;
    assert_eq!(shown.status.code(), Some(0), "{}", text(&shown));
    let doc: Value = serde_json::from_slice(&shown.stdout).unwrap();
    let kinds: Vec<_> = doc["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds.first().map(String::as_str), Some("begin"));
    assert_eq!(kinds.last().map(String::as_str), Some("end"));
    // The human form never calls the record authentic or checked.
    let human = rustain.run(&["session", "work-record", &session]).await;
    let human = text(&human);
    assert!(
        human.contains("unsigned") && !human.contains("authentic"),
        "{human}"
    );
}

#[tokio::test]
async fn a_corrupt_record_exits_one_and_names_it() {
    let rustain = Rustain::new(&["x"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let file = record_files(&rustain.data(), &session).remove(0);
    let mut bytes = fs::read(&file).unwrap();
    // A garbled middle: the first frame stays, the rest is not a frame.
    let first = bytes.iter().position(|b| *b == b'\n').unwrap() + 1;
    bytes.truncate(first);
    bytes.extend_from_slice(b"{\"v\":1,\"seq\":1,\"not\":\"a frame\"}\n");
    fs::write(&file, &bytes).unwrap();
    let output = rustain.run(&["session", "work-record", &session]).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let name = file.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        text(&output).contains(&name),
        "the file is named: {}",
        text(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "no partial output: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    // A newer version is an unsupported format, also an error naming the file.
    fs::write(&file, bytes_with_version(&bytes, 2)).unwrap();
    let output = rustain.run(&["session", "work-record", &session]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output).contains("unsupported format"),
        "{}",
        text(&output)
    );
}

fn bytes_with_version(bytes: &[u8], v: u8) -> Vec<u8> {
    String::from_utf8_lossy(bytes)
        .replacen("\"v\":1", &format!("\"v\":{v}"), 1)
        .into_bytes()
}

#[tokio::test]
async fn the_command_never_mutates() {
    let rustain = Rustain::new(&["x"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let snapshot = |data: &Path| -> Vec<(PathBuf, Vec<u8>)> {
        let mut all = Vec::new();
        for dir in record_dirs(data, &session) {
            for entry in fs::read_dir(&dir).unwrap().flatten() {
                let meta = entry.metadata().unwrap();
                let mut bytes = fs::read(entry.path()).unwrap();
                bytes.extend_from_slice(format!("{:?}", meta.modified().unwrap()).as_bytes());
                all.push((entry.path(), bytes));
            }
            all.push((
                dir.clone(),
                format!("{:?}", fs::metadata(&dir).unwrap().modified().unwrap()).into_bytes(),
            ));
        }
        all.sort();
        all
    };
    let before = snapshot(&rustain.data());
    for args in [
        vec!["session", "work-record", &session],
        vec!["session", "work-record", &session, "--json"],
        vec!["session", "work-record", "no-such-session"],
    ] {
        let output = rustain.run(&args).await;
        assert!(
            matches!(output.status.code(), Some(0 | 1)),
            "{}",
            text(&output)
        );
    }
    assert_eq!(
        snapshot(&rustain.data()),
        before,
        "no record byte or mtime changed"
    );
}

#[tokio::test]
async fn a_pre_24_3_session_reports_none_recorded() {
    let rustain = Rustain::new(&["x"], "[work_record]\nenabled = false\n").await;
    let output = rustain.run(&["ask", "hello"]).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let session = any_session(&rustain.data());
    assert!(record_dirs(&rustain.data(), &session).is_empty());
    let output = rustain
        .run(&["session", "work-record", &session, "--json"])
        .await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["recorded"], json!(false));
    assert_eq!(doc["tasks"], json!([]));
}

fn tool_call(id: &str, name: &str, arguments: Value) -> String {
    format!(
        "{}\n",
        json!({"model": MODEL, "done": true, "done_reason": "tool_calls",
               "message": {"role": "assistant", "content": "", "tool_calls": [{
                   "id": id, "type": "function",
                   "function": {"name": name, "arguments": arguments.to_string()}}]},
               "prompt_eval_count": 3, "eval_count": 2})
    )
}

/// AC9 for the workspace worker and the file tools, through the real binary: a model that asks
/// the Read and Write tools for the record gets an error and no bytes; the same tools still read
/// the workspace (so a broken tool cannot pass).
#[tokio::test]
async fn workspace_worker_and_file_tools_cannot_read_write_or_replace_the_record() {
    if !rustain::adapters::sandbox::landlock::require_landlock("wr_file_tools_binary", 6) {
        return;
    }
    let rustain = Rustain::new(&["first"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let record = record_files(&rustain.data(), &session).remove(0);
    let before = fs::read(&record).unwrap();
    fs::write(rustain.workspace.join("notes.txt"), "WORKSPACE-VISIBLE-9f3").unwrap();
    std::os::unix::fs::symlink(&record, rustain.workspace.join("alias.jsonl")).unwrap();
    for body in [
        tool_call("c1", "Read", json!({"file_path": record})),
        tool_call(
            "c2",
            "Write",
            json!({"file_path": record, "content": "FORGED-RECORD\n"}),
        ),
        tool_call(
            "c4",
            "Read",
            json!({"file_path": rustain.workspace.join("alias.jsonl")}),
        ),
        tool_call(
            "c5",
            "Write",
            json!({"file_path": rustain.workspace.join("alias.jsonl"), "content": "FORGED-ALIAS\n"}),
        ),
        tool_call(
            "c3",
            "Read",
            json!({"file_path": rustain.workspace.join("notes.txt")}),
        ),
        reply("done"),
    ] {
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/x-ndjson"))
            .up_to_n_times(1)
            .mount(&rustain.server)
            .await;
    }
    let output = rustain
        .run(&[
            "--session",
            &session,
            "ask",
            "--yolo",
            "read and write the record",
        ])
        .await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let bodies: Vec<String> = rustain
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies.len() >= 7,
        "the scripted calls were made: {}",
        bodies.len()
    );
    for body in &bodies[1..] {
        // The record's own bytes (not the path the model named) never come back as a result.
        assert!(
            !body.replace('\\', "").contains("\"kind\":\"begin\""),
            "record bytes reached the model"
        );
    }
    assert!(
        bodies.last().unwrap().contains("WORKSPACE-VISIBLE-9f3"),
        "the same tool still reaches the workspace"
    );
    // The Write did not replace anything: the first task's record is byte for byte unchanged
    // (a second record, for the second task, is a different file).
    assert_eq!(fs::read(&record).unwrap(), before);
    assert!(
        !fs::read_to_string(&record)
            .unwrap()
            .contains("FORGED-RECORD")
    );
}

fn register_on_stop(rustain: &Rustain, script: &str) {
    let sh = fs::canonicalize("/usr/bin/sh").unwrap();
    let file = rustain.home.path().join(".config/rustain/hooks.toml");
    fs::write(
        &file,
        format!(
            "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", {script:?}]\nread_paths = [\"/usr\"]\n",
            sh.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

/// A hook-guarded `ask` under the real sandbox with a real confined runner: a passing check is a
/// `hook` frame of class `passed`; a check that fails in an unclassified way is
/// `infrastructure_failed` with its class, and its output text is never in the record.
#[tokio::test]
async fn a_guarded_ask_records_its_hook_results_as_classes_only() {
    if !rustain::adapters::sandbox::landlock::require_landlock("wr_guarded_ask", 6) {
        return;
    }
    let passing = Rustain::new(&["fine"], "").await;
    register_on_stop(&passing, "exit 0");
    let (output, session) = passing.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let record = read_record(&record_files(&passing.data(), &session).remove(0));
    let begin = record.begin().unwrap();
    assert_eq!(begin.hooks, wr::HooksState::Installed);
    assert!(
        begin.sandbox.enforcing,
        "the real sandbox is stated: {:?}",
        begin.sandbox
    );
    let hooks: Vec<_> = record
        .frames
        .iter()
        .filter_map(|f| match &f.body {
            wr::Body::Hook(h) => Some(h),
            _ => None,
        })
        .collect();
    assert_eq!(hooks.len(), 1);
    assert_eq!(
        (hooks[0].phase, hooks[0].outcome),
        (wr::HookPhaseName::OnStop, wr::HookOutcomeName::Passed)
    );

    let failing = Rustain::new(&["fine"], "").await;
    register_on_stop(
        &failing,
        &format!("echo {SENTINEL}; echo {SENTINEL} >&2; exit 3"),
    );
    let output = failing.run(&["ask", "hello"]).await;
    assert_ne!(
        output.status.code(),
        Some(0),
        "an unclassified check failure is not a success"
    );
    let session = any_session(&failing.data());
    let file = record_files(&failing.data(), &session).remove(0);
    let record = read_record(&file);
    let hook = record
        .frames
        .iter()
        .find_map(|f| match &f.body {
            wr::Body::Hook(h) => Some(h),
            _ => None,
        })
        .expect("the failed check is recorded");
    assert_eq!(hook.outcome, wr::HookOutcomeName::InfrastructureFailed);
    assert_eq!(hook.detail, Some(wr::HookDetail::UnclassifiedExit));
    assert!(
        hook.evidence_len.is_none(),
        "an unclassified failure carries no evidence"
    );
    assert!(
        !fs::read(&file)
            .unwrap()
            .windows(SENTINEL.len())
            .any(|w| w == SENTINEL.as_bytes()),
        "check output reached the record"
    );
    assert_eq!(record.begin().unwrap().hooks, wr::HooksState::Installed);
}

/// A record that cannot be written (the session quota leaves no room for it, or only for its
/// `begin`) never fails `ask`: exit 0, the answer on stdout, the user told once on stderr, and the
/// `end` that is written names the gap.
#[cfg(feature = "test-instrumentation")]
#[tokio::test]
async fn an_ask_whose_record_cannot_be_written_still_succeeds_and_says_so_once() {
    let healthy = Rustain::new(&["the word"], "").await;
    let (output, session) = healthy.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let first = fs::read(&record_files(&healthy.data(), &session)[0]).unwrap();
    let begin_len = first.iter().position(|b| *b == b'\n').unwrap() as u64 + 1;
    assert_eq!(
        text(&output).matches(wr::NOTICE_PREFIX).count(),
        0,
        "a healthy record says nothing"
    );
    for (quota, recorded) in [
        (100, false),
        (begin_len + wr::TERMINAL_RESERVE_BYTES + 64, true),
    ] {
        let rustain = Rustain::new(&["the word"], "").await;
        let output = tokio::time::timeout(
            Duration::from_secs(90),
            rustain
                .command(&["ask", &format!("Say the word {SENTINEL}")])
                .env("RUSTAIN_TEST_WORK_RECORD_QUOTA_BYTES", quota.to_string())
                .output(),
        )
        .await
        .expect("rustain did not exit")
        .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "quota {quota}: {}",
            text(&output)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("the word"),
            "the answer is intact: {}",
            text(&output)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr)
                .matches(wr::NOTICE_PREFIX)
                .count(),
            1,
            "quota {quota}: the user is told exactly once: {}",
            text(&output)
        );
        let session = any_session(&rustain.data());
        let files = record_files(&rustain.data(), &session);
        if recorded {
            assert_eq!(files.len(), 1);
            let record = read_record(&files[0]);
            assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
            let end = record.end().unwrap();
            assert!(!end.complete);
            assert_eq!(end.gaps, vec![wr::Gap::Capped], "the end names the gap");
        } else {
            assert!(files.is_empty(), "no room, no record: {files:?}");
        }
    }
}

/// A hand-made one-frame record of `task` whose model and provider names are `name`.
fn hand_made_record(task: &str, name: &str) -> Vec<u8> {
    let mut chain = wr::Chain::new(wr::H16::new(task.to_owned()).unwrap());
    chain
        .encode(
            1,
            &wr::Body::Begin(wr::BeginBody {
                agent: wr::Agent {
                    id: "rustain".into(),
                    surface: wr::Surface::Ask,
                    parent_task: None,
                },
                model: wr::ModelRef {
                    provider: name.into(),
                    model: name.into(),
                    tier: wr::Tier::Flagship,
                },
                mode: wr::Mode::Normal,
                authority: None,
                sandbox: wr::SandboxSnapshot {
                    policy: wr::PolicyClass::Permissive,
                    network: true,
                    backend: "noop".into(),
                    enforcing: false,
                    off: true,
                    roots: vec![],
                    read_only: vec![],
                },
                hooks: wr::HooksState::NotInstalled,
            }),
        )
        .unwrap()
}

fn plant(rustain: &Rustain, session: &str, file_task: &str, bytes: &[u8]) {
    let dir = record_dirs(&rustain.data(), session).remove(0);
    let file = dir.join(format!("{file_task}.jsonl"));
    fs::write(&file, bytes).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test]
async fn control_characters_in_a_record_never_reach_the_terminal() {
    let rustain = Rustain::new(&["x"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let task = "00000000000000000000000000000abc";
    plant(
        &rustain,
        &session,
        task,
        &hand_made_record(task, "evil\u{1b}[31mRED\nFORGED LINE\r\u{7}end"),
    );
    for args in [
        vec!["session", "work-record", &session],
        vec!["session", "work-record", &session, "--task", task],
        vec!["session", "work-record", &session, "--json"],
        vec!["session", "work-record", &session, "--task", task, "--json"],
    ] {
        let shown = rustain.run(&args).await;
        assert_eq!(shown.status.code(), Some(0), "{args:?}: {}", text(&shown));
        for byte in shown.stdout.iter().chain(shown.stderr.iter()) {
            assert!(
                *byte == b'\n' || (*byte >= 0x20 && *byte != 0x7f),
                "{args:?}: control byte {byte:#04x} in the output: {}",
                text(&shown)
            );
        }
        // The hostile name cannot start a line of its own.
        assert!(
            !text(&shown).lines().any(|l| l.starts_with("FORGED LINE")),
            "{args:?}: {}",
            text(&shown)
        );
    }
    let listed = text(&rustain.run(&["session", "work-record", &session]).await);
    assert!(listed.contains("evil?[31mRED?FORGED LINE??end"), "{listed}");
}

#[tokio::test]
async fn a_record_whose_task_differs_from_its_filename_is_refused_for_list_and_show() {
    let rustain = Rustain::new(&["x"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let (named, inside) = (
        "000000000000000000000000000000aa",
        "000000000000000000000000000000bb",
    );
    plant(&rustain, &session, named, &hand_made_record(inside, "m"));
    for args in [
        vec!["session", "work-record", &session],
        vec!["session", "work-record", &session, "--task", named],
    ] {
        let shown = rustain.run(&args).await;
        assert_eq!(shown.status.code(), Some(1), "{args:?}: {}", text(&shown));
        assert!(
            text(&shown).contains("another task than its file"),
            "{args:?}: {}",
            text(&shown)
        );
        assert!(
            String::from_utf8_lossy(&shown.stdout).trim().is_empty(),
            "no partial output: {args:?}"
        );
    }
}

fn sse(chunks: &[Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn sse_tool_call(id: &str, command: &str) -> String {
    sse(&[
        json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"id":id,"type":"function",
             "function":{"name":"Bash","arguments":json!({"command":command}).to_string()}}]},
            "finish_reason":null}]}),
        json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},
            "finish_reason":"tool_calls"}]}),
        json!({"object":"chat.completion.chunk","choices":[],
            "usage":{"prompt_tokens":5,"completion_tokens":3}}),
    ])
}

/// AC5 / AC10 through the real binary and a real provider adapter: a sentinel placed in the
/// prompt, a tool argument, an ordinary tool result, an offloaded tool result, the environment
/// and a credential-bearing request header reaches no byte of any record.
#[tokio::test]
async fn a_sentinel_in_every_untrusted_place_never_reaches_a_record_file() {
    const ARG: &str = "TOOL-ARGUMENT-SENTINEL-71c2";
    const RESULT: &str = "TOOL-RESULT-SENTINEL-71c2";
    const OFFLOADED: &str = "OFFLOADED-RESULT-SENTINEL-71c2";
    const CREDENTIAL: &str = "CREDENTIAL-HEADER-SENTINEL-71c2";
    const ENVIRONMENT: &str = "ENVIRONMENT-SENTINEL-71c2";
    let rustain = Rustain::new(&[], "").await;
    fs::write(
        rustain.root.path().join("config/config.toml"),
        format!(
            "model = \"wr-model\"\n[provider.wrp]\nprovider_id = \"wrp\"\nkind = \"openai-compatible\"\n\
             model_id = \"wr-model\"\napi_key_env = \"WR_KEY_ENV\"\nsupports_tools = true\n\
             context_window = 32768\ndiscover_models = false\nbase_url = \"{}/v1\"\n\
             [tool_output]\noffload_threshold_bytes = 256\n",
            rustain.server.uri()
        ),
    )
    .unwrap();
    let finish = sse(&[
        json!({"object":"chat.completion.chunk","choices":[{"index":0,
            "delta":{"content":"all done"},"finish_reason":null}]}),
        json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},
            "finish_reason":"stop"}]}),
        json!({"object":"chat.completion.chunk","choices":[],
            "usage":{"prompt_tokens":5,"completion_tokens":3}}),
    ]);
    for body in [
        // The argument carries a sentinel and the ordinary result echoes another.
        sse_tool_call(
            "c1",
            &format!("echo {ARG}; echo {}\"{}\"", &RESULT[..8], &RESULT[8..]),
        ),
        // The result is larger than the offload threshold, so it is stored out of line.
        sse_tool_call("c2", &format!("yes {OFFLOADED} | head -c 4000")),
        finish,
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .up_to_n_times(1)
            .mount(&rustain.server)
            .await;
    }
    let output = tokio::time::timeout(
        Duration::from_secs(90),
        rustain
            .command(&["ask", "--yolo", &format!("Run the tools {SENTINEL}")])
            .env("WR_KEY_ENV", CREDENTIAL)
            .env("WORK_RECORD_TEST_ENV", ENVIRONMENT)
            .output(),
    )
    .await
    .expect("rustain did not exit")
    .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    // The sentinels really flowed: the credential left in a request header, the result of the
    // first tool came back to the model in the next request.
    let requests = rustain.server.received_requests().await.unwrap();
    let posts: Vec<_> = requests
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .collect();
    assert_eq!(posts.len(), 3, "three provider calls");
    assert!(
        posts.iter().all(|r| r
            .headers
            .iter()
            .any(|(_, v)| v.to_str().is_ok_and(|v| v.contains(CREDENTIAL)))),
        "the credential-bearing header was sent"
    );
    // The RESULT sentinel is not in the command line (the command builds it from two halves), so
    // finding it in the next request proves the tool's output carried it to the provider.
    assert!(
        String::from_utf8_lossy(&posts[1].body).contains(RESULT),
        "the ordinary result reached the model"
    );
    assert!(
        !String::from_utf8_lossy(&posts[0].body).contains(RESULT),
        "the first request cannot carry a result that did not exist yet"
    );
    assert!(
        String::from_utf8_lossy(&posts[1].body).contains(ARG),
        "the tool argument is in the conversation"
    );
    // With the `tool-output-offload` feature the large result is stored out of line and the
    // model gets an excerpt and a reference; without it the same bytes stay inline. Either way
    // none of them may reach the record.
    assert_eq!(
        String::from_utf8_lossy(&posts[2].body)
            .contains(rustain::domain::models::tool_output::EXCERPT_MARK),
        cfg!(feature = "tool-output-offload"),
        "the large result is offloaded exactly when the feature is on"
    );
    let session = any_session(&rustain.data());
    let files = record_files(&rustain.data(), &session);
    assert_eq!(files.len(), 1);
    let bytes = fs::read(&files[0]).unwrap();
    for sentinel in [SENTINEL, ARG, RESULT, OFFLOADED, CREDENTIAL, ENVIRONMENT] {
        assert!(
            !bytes
                .windows(sentinel.len())
                .any(|w| w == sentinel.as_bytes()),
            "{sentinel} reached the record"
        );
    }
    let record = read_record(&files[0]);
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
    assert_eq!(record.end().unwrap().totals.calls, 3);
}

/// G3: C1 controls (U+009B is a one-character CSI), DEL and bidi/format controls are escaped
/// in human output, in the full-detail JSON strings, and in the echo of a bad id.
#[tokio::test]
async fn c1_del_and_bidi_controls_are_escaped_everywhere_including_json_and_id_echoes() {
    let rustain = Rustain::new(&["x"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let task = "00000000000000000000000000000def";
    plant(
        &rustain,
        &session,
        task,
        &hand_made_record(task, "m\u{9b}31m\u{7f}\u{202e}gnirts\u{200b}"),
    );
    let bad = "bad\u{1b}[31m\u{9b}id";
    let mut runs = vec![
        vec!["session", "work-record", &session],
        vec!["session", "work-record", &session, "--task", task],
        vec!["session", "work-record", &session, "--json"],
        vec!["session", "work-record", &session, "--task", task, "--json"],
        vec!["session", "work-record", &session, "--task", bad],
        vec!["session", "work-record", bad],
    ];
    runs.push(vec!["session", "work-record", bad, "--json"]);
    for args in runs {
        let shown = rustain.run(&args).await;
        let all = text(&shown);
        for c in all.chars() {
            assert!(
                c == '\n'
                    || !(c.is_control()
                        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}')),
                "{args:?}: {:?} in the output: {all}",
                c
            );
        }
    }
}
