//! Story 23-8 W1 (daemon leg) — `--record-local-traces` on the real
//! `rustain daemon start`, foreground and detached (the detached `daemon __run`
//! re-exec included).
//!
//! Every test drives the built binary against the benign canned loopback
//! Anthropic stub of `tests/common/daemon_proc.rs`, sends one real `UserMessage`
//! through the real local socket (`daemon attach --plain`: an authenticated
//! `TrustedLocal` + `ReadWrite` connection) and reads the files the daemon wrote
//! under the isolated `RUSTAIN_DATA_DIR`. No grant, span or ledger row is
//! hand-authored; no wait is a fixed sleep (deadline polls on the stub's
//! recorded request, the attach client's streamed reply line, and the files).
//!
//! Added W1 witnesses (same real binary, same stub, loopback only):
//! * a second, genuinely read-only `daemon attach --plain` (the writer slot is
//!   held by a first attach, so the daemon itself grants `ReadOnly`) sends a
//!   `UserMessage` and receives the daemon's real `read-only` refusal; zero
//!   model requests, usage rows or spans exist before an authorised control
//!   turn on the writer connection of the SAME flagged daemon, which then
//!   produces exactly one request, one usage row and one span;
//! * the same shape over the nonlocal `Peer` tier with the writer slot VACANT
//!   and `read_only_ok=false` (so only the tier can cause the refusal),
//!   authenticated with the machine's real Ed25519 identity key through the
//!   documented challenge proof (no forged trust); the local writer attaches
//!   only afterwards, for the control;
//! * (`--features a2a`) the public loopback A2A route of the same flagged
//!   daemon (`--serve-a2a=127.0.0.1:0`, the daemon-reported address), whose
//!   consent gate answers `auth-required` without a model call.
//!
//! Coverage limits (not exercised here, by design):
//! * an *admitted* nonlocal model turn (A2A peer task, channel, scheduled/cron)
//!   is not witnessed: the A2A route parks an unconsented pseudonymous caller on
//!   an operator approval (no model call), and channel/cron origins need an
//!   external service or a real clock; "no grant for those origins" for an
//!   admitted turn stays covered by the production unit tests;
//! * the negative "no span" assertions after the control turn run after
//!   `daemon stop` has ended the process, so a late write cannot race the
//!   check; "never" for a still running process is not claimed.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use rustain::adapters::daemon::protocol::{
    AttachMode, ClientFrame, ConnectionTier, DaemonFrame, PROTOCOL_VERSION, ProtocolError,
    read_frame, write_frame,
};
use rustain::adapters::rap::IdentityKeyStore;
use rustain::infrastructure::paths::workspace_hash;
use serde_json::Value;
use tokio::net::UnixStream;

use crate::common::daemon_proc::{
    DEFAULT_REPLY, DaemonProc, Env, PlainAttach, Reply, STUB_API_KEY, Stub, poll_until,
};
use crate::common::store_report::store_report;

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(60);
const FILES: Duration = Duration::from_secs(30);
const EXIT: Duration = Duration::from_secs(30);

const FLAG: &str = "--record-local-traces";
const SPAN_NAME: &str = "rustain.provider.stream_completion";

#[derive(Clone, Copy)]
enum Launch {
    Foreground,
    Detached,
}

/// One complete (LF-terminated) JSONL file per session id under `<data>/<sub>`,
/// as `(file name, rows)`, sorted by name. A missing directory is empty.
fn read_jsonl_dir(data: &Path, sub: &str) -> Vec<(String, Vec<String>)> {
    let entries = match std::fs::read_dir(data.join(sub)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("read {sub} directory: {error}"),
    };
    let mut files: Vec<(String, Vec<String>)> = entries
        .map(|entry| entry.expect("read dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("read jsonl file");
            // Only whole, LF-terminated rows count as written.
            let complete = text.strip_suffix('\n').unwrap_or("");
            let rows = if complete.is_empty() {
                Vec::new()
            } else {
                complete.split('\n').map(str::to_owned).collect()
            };
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, rows)
        })
        .collect();
    files.sort();
    files
}

fn row_count(files: &[(String, Vec<String>)]) -> usize {
    files.iter().map(|(_, rows)| rows.len()).sum()
}

/// The whole trace store as `file name -> raw bytes`, including empty and torn
/// files. A missing directory is an empty store; any other failure, and any
/// non-regular entry, is a test failure.
fn trace_store(data: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let dir = data.join("traces");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return std::collections::BTreeMap::new();
        }
        Err(error) => panic!("read trace directory: {error}"),
    };
    entries
        .map(|entry| {
            let path = entry.expect("read trace dir entry").path();
            let meta = std::fs::symlink_metadata(&path).expect("trace entry metadata");
            assert!(
                meta.is_file(),
                "non-regular trace entry: {}",
                path.display()
            );
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&path).expect("read trace file"))
        })
        .collect()
}

/// Bounded `daemon stop` for cleanup paths: never waits past `EXIT`.
fn bounded_stop(env: &Env) {
    let Ok(mut child) = env.command(&["daemon", "stop"]).spawn() else {
        return;
    };
    let deadline = std::time::Instant::now() + EXIT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Best-effort `daemon stop` for the isolated `Env` if a fixture step panics
/// before the orderly stop, so a detached child is never stranded. Foreground
/// daemons are already covered by their `ChildGuard`.
struct StopOnDrop<'a> {
    env: &'a Env,
    armed: bool,
}

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            bounded_stop(self.env);
        }
    }
}

/// Start a daemon (flagged or not), send one turn through a real attach,
/// wait for the streamed reply and the ordinary usage row of this invocation,
/// stop it, and return only after it exited.
/// `turn_index` is the zero-based arrival index of the model request.
async fn one_daemon_turn(
    env: &Env,
    stub: &Stub,
    launch: Launch,
    flagged: bool,
    turn_index: usize,
    prompt: &str,
) {
    // The attach client prints provider text without a trailing newline, so the
    // line-buffered witness only sees it when the reply itself ends in LF.
    stub.script(turn_index, Reply::text(&format!("{DEFAULT_REPLY}\n")));

    let mut args: Vec<&str> = Vec::new();
    if flagged {
        args.push(FLAG);
    }
    args.extend(["daemon", "start"]);

    let mut foreground: Option<DaemonProc> = None;
    match launch {
        Launch::Foreground => {
            args.push("--foreground");
            let mut daemon = DaemonProc {
                proc: env.spawn(&args, false),
            };
            daemon.wait_ready(env, START).await;
            foreground = Some(daemon);
        }
        Launch::Detached => {
            let started = env.run(&args, START).await;
            assert_eq!(started.code(), Some(0), "detached start: {started:?}");
        }
    }
    let mut stop_guard = StopOnDrop { env, armed: true };

    let mut attach = PlainAttach::spawn(env);
    attach.send_line(prompt);
    let requests = stub.wait_for_requests(turn_index + 1, TURN).await;
    assert_eq!(
        requests.len(),
        turn_index + 1,
        "exactly one model call per direct UserMessage"
    );
    let reply = attach
        .wait_for_line(|line| line.contains(DEFAULT_REPLY), TURN)
        .await;
    assert!(
        reply.is_some(),
        "the terminal reply never reached the attached client\n{}",
        attach.proc.diagnostics()
    );

    // The usage row is the ordinary settlement witness: once it exists for
    // this invocation the provider operation has completed.
    let expected_rows = turn_index + 1;
    poll_until(FILES, "usage ledger row for this invocation", || {
        (row_count(&read_jsonl_dir(&env.data_dir, "usage")) >= expected_rows).then_some(())
    })
    .await;

    attach.close_stdin();
    let attach_exit = attach.proc.wait_exit(EXIT).await;
    assert!(attach_exit.success(), "{}", attach.proc.diagnostics());

    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    stop_guard.armed = false;
    if let Some(mut daemon) = foreground {
        daemon.proc.wait_exit(EXIT).await;
    }
}

fn assert_decimal_nanos(value: &Value, what: &str) -> u64 {
    let text = value
        .as_str()
        .unwrap_or_else(|| panic!("{what} must be a JSON string: {value}"));
    assert!(
        !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text == "0" || !text.starts_with('0')),
        "{what} must be canonical unsigned decimal: {text:?}"
    );
    let nanos: u64 = text.parse().expect("fits u64");
    assert!(nanos > 0, "{what} must be positive");
    nanos
}

fn assert_hex_id(value: &Value, len: usize, what: &str) {
    let text = value
        .as_str()
        .unwrap_or_else(|| panic!("{what} must be a JSON string: {value}"));
    assert_eq!(text.len(), len, "{what} length: {text:?}");
    assert!(
        text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{what} must be lower-case hex: {text:?}"
    );
    assert!(text.bytes().any(|b| b != b'0'), "{what} must be nonzero");
}

/// Exactly the AC5 `span` shape, `ok` outcome, nothing else.
fn assert_ok_span(row: &str) {
    let value: Value = serde_json::from_str(row).expect("span row is JSON");
    let object = value.as_object().expect("span row is an object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "endUnixNano",
            "name",
            "outcome",
            "spanId",
            "startUnixNano",
            "traceId",
            "v"
        ],
        "span row must carry exactly the AC5 fields: {row}"
    );
    assert_eq!(object["v"], Value::from(1));
    assert_eq!(object["name"], Value::from(SPAN_NAME));
    assert_hex_id(&object["traceId"], 32, "traceId");
    assert_hex_id(&object["spanId"], 16, "spanId");
    let start = assert_decimal_nanos(&object["startUnixNano"], "startUnixNano");
    let end = assert_decimal_nanos(&object["endUnixNano"], "endUnixNano");
    assert!(end >= start, "end before start: {row}");
    assert_eq!(object["outcome"], Value::from("ok"));
}

/// A flagged daemon's directory/file are private and the file name is the ledger key.
fn assert_private_store(data: &Path, trace_file: &str) {
    let dir_mode = std::fs::metadata(data.join("traces"))
        .expect("trace dir")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "trace dir mode {dir_mode:o}");
    let file_mode = std::fs::metadata(data.join("traces").join(trace_file))
        .expect("trace file")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600, "trace file mode {file_mode:o}");
}

/// No prompt, reply, endpoint, credential or model text in any trace byte.
fn assert_content_free(data: &Path, env: &Env, stub: &Stub, prompt: &str) {
    for entry in std::fs::read_dir(data.join("traces")).expect("trace dir") {
        let path = entry.expect("entry").path();
        let text = std::fs::read_to_string(&path).expect("trace file");
        for secret in [
            prompt,
            DEFAULT_REPLY,
            stub.url(),
            STUB_API_KEY,
            "c2-stub",
            env.workspace.to_str().unwrap(),
        ] {
            assert!(
                !text.contains(secret),
                "trace file {} leaks {secret:?}: {text}",
                path.display()
            );
        }
    }
}

/// The scenario behind the single-run tests: one direct `UserMessage`, then
/// compare the ordinary ledger with the trace store.
async fn single_run(launch: Launch, flagged: bool) {
    let prompt = "T238-DAEMON-PROMPT-ONE";
    let stub = Stub::start().await;
    let env = Env::new(&stub);

    one_daemon_turn(&env, &stub, launch, flagged, 0, prompt).await;

    // The ordinary usage ledger is written regardless of the flag.
    let usage = poll_until(FILES, "one usage ledger row", || {
        let files = read_jsonl_dir(&env.data_dir, "usage");
        (row_count(&files) >= 1).then_some(files)
    })
    .await;
    assert_eq!(row_count(&usage), 1, "one admitted call = one usage row");
    let ledger_row: Value = serde_json::from_str(&usage[0].1[0]).expect("ledger row is JSON");
    assert!(
        ledger_row.get("traceId").is_none() && ledger_row.get("spanId").is_none(),
        "the usage row never gains trace identifiers: {ledger_row}"
    );

    let traces = read_jsonl_dir(&env.data_dir, "traces");
    if flagged {
        // Appended after settlement: poll for it (process already exited, so the
        // row either exists now or never will).
        assert_eq!(
            traces.len(),
            1,
            "one session trace file expected: {traces:?}\n{}",
            store_report(&env.data_dir)
        );
        assert_eq!(traces[0].1.len(), 1, "one logical provider operation");
        assert_ok_span(&traces[0].1[0]);
        assert_eq!(
            traces[0].0, usage[0].0,
            "trace file is keyed by the ledger key"
        );
        assert_private_store(&env.data_dir, &traces[0].0);
        assert_content_free(&env.data_dir, &env, &stub, prompt);
    } else {
        assert!(
            traces.is_empty(),
            "an unflagged daemon records no span: {traces:?}"
        );
        assert!(
            !env.data_dir.join("traces").exists(),
            "an unflagged daemon never creates the trace directory"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreground_flagged_daemon_records_one_span_for_a_direct_user_message() {
    single_run(Launch::Foreground, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detached_flagged_daemon_forwards_consent_through_the_reexec_child() {
    single_run(Launch::Detached, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreground_unflagged_daemon_records_usage_but_no_trace_path() {
    single_run(Launch::Foreground, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detached_unflagged_daemon_records_usage_but_no_trace_path() {
    single_run(Launch::Detached, false).await;
}

/// Restart WITHOUT the flag: the earlier lifetime's span stays byte-for-byte,
/// the new lifetime adds a usage row and no span (no persisted/implicit consent).
async fn restart_without_flag(launch: Launch) {
    let stub = Stub::start().await;
    let env = Env::new(&stub);

    one_daemon_turn(&env, &stub, launch, true, 0, "T238-RESTART-FIRST").await;
    let usage = poll_until(FILES, "first usage row", || {
        let files = read_jsonl_dir(&env.data_dir, "usage");
        (row_count(&files) >= 1).then_some(files)
    })
    .await;
    assert_eq!(row_count(&usage), 1);
    let first = read_jsonl_dir(&env.data_dir, "traces");
    assert_eq!(
        row_count(&first),
        1,
        "flagged lifetime recorded one span\n{}",
        store_report(&env.data_dir)
    );
    assert_ok_span(&first[0].1[0]);
    let first_store = trace_store(&env.data_dir);
    assert_eq!(
        first_store.len(),
        1,
        "one trace file after the flagged lifetime"
    );

    one_daemon_turn(&env, &stub, launch, false, 1, "T238-RESTART-SECOND").await;
    let usage = poll_until(FILES, "second usage row", || {
        let files = read_jsonl_dir(&env.data_dir, "usage");
        (row_count(&files) >= 2).then_some(files)
    })
    .await;
    assert_eq!(
        row_count(&usage),
        2,
        "the unflagged lifetime still writes its ordinary ledger row"
    );

    let after = read_jsonl_dir(&env.data_dir, "traces");
    assert_eq!(
        row_count(&after),
        1,
        "a restart without the flag adds no span: {after:?}"
    );
    assert_eq!(
        first_store,
        trace_store(&env.data_dir),
        "the whole trace store (names and raw bytes, no new empty/torn file) is untouched"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreground_restart_without_the_flag_resets_consent() {
    restart_without_flag(Launch::Foreground).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detached_restart_without_the_flag_resets_consent() {
    restart_without_flag(Launch::Detached).await;
}

// ---------------------------------------------------------------------------
// Denied (read-only / nonlocal) connections on a flagged daemon.
// ---------------------------------------------------------------------------

/// A flagged foreground daemon. [`Scenario::attach_writer`] adds a real,
/// authenticated `TrustedLocal` + `ReadWrite` attach; every connection opened
/// while it is held is granted `ReadOnly` by the daemon itself.
struct Scenario {
    stub: Stub,
    env: Env,
    daemon: Option<DaemonProc>,
    writer: Option<PlainAttach>,
    stopped: bool,
}

impl Drop for Scenario {
    fn drop(&mut self) {
        if !self.stopped {
            bounded_stop(&self.env);
        }
    }
}

impl Scenario {
    async fn start_daemon(global: &[&str], prepare: impl FnOnce(&mut Env)) -> Self {
        let stub = Stub::start().await;
        let mut env = Env::new(&stub);
        prepare(&mut env);
        stub.script(0, Reply::text(&format!("{DEFAULT_REPLY}\n")));

        let mut args: Vec<&str> = vec![FLAG];
        args.extend_from_slice(global);
        args.extend(["daemon", "start", "--foreground"]);
        let mut daemon = DaemonProc {
            proc: env.spawn(&args, false),
        };
        daemon.wait_ready(&env, START).await;
        Self {
            stub,
            env,
            daemon: Some(daemon),
            writer: None,
            stopped: false,
        }
    }

    /// Take the writer slot and wait for the daemon's `ReadWrite` grant.
    async fn attach_writer(&mut self) {
        let writer = PlainAttach::spawn(&self.env);
        let granted = writer
            .wait_for_line(|line| line.contains("attached (writer)"), START)
            .await;
        assert!(
            granted.is_some(),
            "the attach must be granted the writer slot\n{}",
            writer.proc.diagnostics()
        );
        self.writer = Some(writer);
    }

    /// Nothing reached the provider, the usage ledger or the trace store (no
    /// file at all, not even an empty one).
    fn assert_nothing_admitted(&self, what: &str) {
        assert!(
            self.stub.requests().is_empty(),
            "{what}: a model request reached the provider: {:?}",
            self.stub.requests()
        );
        assert_eq!(
            row_count(&read_jsonl_dir(&self.env.data_dir, "usage")),
            0,
            "{what}: a usage row was written"
        );
        assert!(
            trace_store(&self.env.data_dir).is_empty(),
            "{what}: the trace store is not empty"
        );
    }

    /// The authorised positive control: one direct `UserMessage` on the writer
    /// connection of this same flagged daemon, then an orderly stop.
    async fn control_and_stop(&mut self, prompt: &str) {
        let writer = self.writer.as_mut().expect("writer attach");
        writer.send_line(prompt);
        let requests = self.stub.wait_for_requests(1, TURN).await;
        assert_eq!(requests.len(), 1, "exactly one model call for the control");
        let reply = writer
            .wait_for_line(|line| line.contains(DEFAULT_REPLY), TURN)
            .await;
        assert!(
            reply.is_some(),
            "the control reply never reached the writer\n{}",
            writer.proc.diagnostics()
        );
        poll_until(FILES, "usage ledger row for the control", || {
            (row_count(&read_jsonl_dir(&self.env.data_dir, "usage")) >= 1).then_some(())
        })
        .await;

        let mut writer = self.writer.take().expect("writer attach");
        writer.close_stdin();
        let exit = writer.proc.wait_exit(EXIT).await;
        assert!(exit.success(), "{}", writer.proc.diagnostics());

        let stopped = self.env.daemon_stop().await;
        assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
        self.stopped = true;
        if let Some(mut daemon) = self.daemon.take() {
            daemon.proc.wait_exit(EXIT).await;
        }
    }

    /// After the stop: the control — and only the control — was requested,
    /// settled in the ordinary ledger and recorded as the single span of the
    /// same session.
    fn assert_only_control_recorded(&self, control: &str, never: &[&str]) {
        let requests = self.stub.requests();
        assert_eq!(requests.len(), 1, "only the control reached the provider");
        let request_text = requests[0].to_string();
        assert!(request_text.contains(control), "control prompt not sent");
        for denied in never {
            assert!(
                !request_text.contains(denied),
                "a denied message reached the provider: {denied}"
            );
        }
        let usage = read_jsonl_dir(&self.env.data_dir, "usage");
        assert_eq!(row_count(&usage), 1, "one admitted call = one usage row");
        let traces = read_jsonl_dir(&self.env.data_dir, "traces");
        assert_eq!(
            traces.len(),
            1,
            "one session trace file: {traces:?}\n{}",
            store_report(&self.env.data_dir)
        );
        assert_eq!(traces[0].1.len(), 1, "exactly the control's span");
        assert_ok_span(&traces[0].1[0]);
        assert_eq!(traces[0].0, usage[0].0, "trace file keyed by ledger key");
        assert_private_store(&self.env.data_dir, &traces[0].0);
        assert_content_free(&self.env.data_dir, &self.env, &self.stub, control);
        for denied in never {
            assert_content_free(&self.env.data_dir, &self.env, &self.stub, denied);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_only_attach_user_message_is_refused_and_records_nothing() {
    let denied_prompt = "T238-READ-ONLY-DENIED-PROMPT";
    let control_prompt = "T238-READ-ONLY-CONTROL-PROMPT";
    let mut scenario = Scenario::start_daemon(&[], |_| {}).await;
    scenario.attach_writer().await;

    let mut reader = PlainAttach::spawn(&scenario.env);
    let granted = reader
        .wait_for_line(|line| line.contains("attached (read-only"), START)
        .await;
    assert!(
        granted.is_some(),
        "a second attach must be granted read-only by the daemon\n{}",
        reader.proc.diagnostics()
    );
    reader.send_line(denied_prompt);
    let refusal = reader
        .proc
        .stderr
        .wait_for_line(
            |line| line.contains("[daemon error]") && line.contains("read-only"),
            TURN,
        )
        .await;
    assert!(
        refusal.is_some(),
        "the daemon never refused the read-only UserMessage\nstdout:\n{}\nstderr:\n{}",
        reader.proc.stdout.text(),
        reader.proc.stderr.text()
    );
    scenario.assert_nothing_admitted("read-only UserMessage");

    scenario.control_and_stop(control_prompt).await;
    reader.close_stdin();
    scenario.assert_only_control_recorded(control_prompt, &[denied_prompt]);
}

/// A real nonlocal (`Peer` tier) attachment: the machine's own Ed25519 identity
/// answers the daemon's one-use challenge exactly like the production client.
/// `read_only_ok` is false, so only the `Peer` tier can make the grant read-only
/// while the writer slot is vacant. The caller bounds the whole exchange.
async fn peer_attach(env: &Env) -> UnixStream {
    let socket = env
        .data_dir
        .join("daemons")
        .join(format!("{}.sock", workspace_hash(&env.workspace)));
    // The daemon binds its socket after it has started; under a loaded runner a
    // connect can land before `listen`, so retry until the bound deadline.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut stream = loop {
        match UnixStream::connect(&socket).await {
            Ok(stream) => break stream,
            Err(error)
                if std::time::Instant::now() < deadline
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(error) => panic!("connect to the daemon socket: {error:?}"),
        }
    };
    let nonce = match read_frame::<_, DaemonFrame>(&mut stream)
        .await
        .expect("read AttachChallenge")
    {
        Some(DaemonFrame::AttachChallenge { nonce }) => nonce,
        other => panic!("expected AttachChallenge, got {other:?}"),
    };
    let signer = IdentityKeyStore::new(env.data_dir.as_path())
        .load_or_generate()
        .expect("machine identity key");
    let read_only_ok = false;
    let tier = ConnectionTier::Peer;
    let proof = signer.attach_proof(&nonce, PROTOCOL_VERSION, tier.proof_tag(), read_only_ok);
    write_frame(
        &mut stream,
        &ClientFrame::Attach {
            protocol_version: PROTOCOL_VERSION,
            read_only_ok,
            tier,
            challenge_nonce: nonce,
            identity: signer.identity().clone(),
            proof,
        },
    )
    .await
    .expect("write the proof-bearing Attach");
    match read_frame::<_, DaemonFrame>(&mut stream)
        .await
        .expect("read AttachAck")
    {
        Some(DaemonFrame::AttachAck { granted_mode, .. }) => {
            assert_eq!(granted_mode, AttachMode::ReadOnly, "peer tier is read-only");
        }
        other => panic!("expected AttachAck, got {other:?}"),
    }
    stream
}

/// Send one `UserMessage` on `stream` and return the daemon's first `Error`.
async fn user_message_refusal(stream: &mut UnixStream, text: &str) -> ProtocolError {
    write_frame(
        stream,
        &ClientFrame::UserMessage {
            text: text.to_owned(),
            images: vec![],
        },
    )
    .await
    .expect("write the UserMessage");
    loop {
        match read_frame::<_, DaemonFrame>(stream)
            .await
            .expect("read the daemon's answer")
        {
            Some(DaemonFrame::Error(error)) => return error,
            Some(_) => {}
            None => panic!("the daemon closed the connection without refusing"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nonlocal_peer_tier_user_message_is_refused_with_the_writer_slot_vacant() {
    let denied_prompt = "T238-PEER-TIER-DENIED-PROMPT";
    let control_prompt = "T238-PEER-TIER-CONTROL-PROMPT";
    // No writer is attached: a refusal here is owed to the Peer tier alone.
    let mut scenario = Scenario::start_daemon(&[], |_| {}).await;

    let refusal = tokio::time::timeout(TURN, async {
        let mut peer = peer_attach(&scenario.env).await;
        let refusal = user_message_refusal(&mut peer, denied_prompt).await;
        (peer, refusal)
    })
    .await
    .expect("the peer-tier handshake and refusal exceeded their deadline");
    let (peer, refusal) = refusal;
    assert!(
        matches!(refusal, ProtocolError::ReadOnly),
        "expected the real read-only refusal, got {refusal:?}"
    );
    scenario.assert_nothing_admitted("peer-tier UserMessage");

    // Positive control on the same daemon, with the peer still connected: the
    // writer slot was vacant, so the local attach is granted it.
    scenario.attach_writer().await;
    scenario.control_and_stop(control_prompt).await;
    drop(peer);
    scenario.assert_only_control_recorded(control_prompt, &[denied_prompt]);
}

/// The listener address the daemon itself reported (`--serve-a2a=127.0.0.1:0`).
#[cfg(feature = "a2a")]
async fn a2a_reported_addr(env: &Env) -> std::net::SocketAddr {
    let dir = env.log_path.parent().expect("log directory").to_path_buf();
    let prefix = env
        .log_path
        .file_name()
        .expect("log file name")
        .to_string_lossy()
        .into_owned();
    poll_until(FILES, "the daemon-reported A2A listener address", || {
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            })
            .collect();
        names.sort();
        names
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
            .filter(|line| line.contains("A2A listener bound"))
            .find_map(|line| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix("bound_addr="))
                    .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
            })
    })
    .await
}

/// The public loopback A2A route of a flagged daemon. The daemon enforces
/// sender consent, so the unconsented pseudonymous caller is parked on an
/// operator approval: no model call, no usage, no span. This is a real refusal
/// witness, not an admitted nonlocal turn (see the module's coverage limits).
#[cfg(feature = "a2a")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a2a_loopback_route_on_a_flagged_daemon_makes_no_model_call_and_no_span() {
    let control_prompt = "T238-A2A-CONTROL-PROMPT";
    let denied_prompt = "T238-A2A-DENIED-PROMPT";
    let mut scenario = Scenario::start_daemon(
        &["--profile", "a2aallow", "--serve-a2a=127.0.0.1:0"],
        |env| {
            env.set_extra_env("RUST_LOG", "rustain=info");
            // OD-2: the listener's admission policy is a user-profile setting.
            env.write_profile(
                "a2aallow",
                &format!(
                    "{}\n[tools.config.a2a_server]\nadmission = \"allow\"\n",
                    crate::common::daemon_proc::profile_toml("a2aallow", "coding", None)
                ),
            );
        },
    )
    .await;
    let addr = a2a_reported_addr(&scenario.env).await;
    assert!(addr.ip().is_loopback() && addr.port() != 0, "bound {addr}");

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(TURN)
        .build()
        .expect("loopback http client");
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "message/send",
        "params": { "message": {
            "kind": "message",
            "messageId": "t238-a2a-1",
            "role": "user",
            "parts": [{ "kind": "text", "text": denied_prompt }],
        }},
    });
    let answer: Value = tokio::time::timeout(TURN, async {
        client
            .post(format!("http://{addr}/"))
            .json(&body)
            .send()
            .await
            .expect("loopback A2A request")
            .json()
            .await
            .expect("JSON-RPC answer")
    })
    .await
    .expect("the A2A request exceeded its deadline");
    assert!(
        answer.get("error").is_none(),
        "the route must answer with a task, not a JSON-RPC error: {answer}"
    );
    // `setup_task` (adapters/a2a/server.rs): the daemon enforces sender consent,
    // so an unconsented pseudonymous caller gets a pending admission approval and
    // the wire task is `auth-required` (`rap_to_wire(AuthRequired)`); no model
    // turn starts until an operator decides.
    assert_eq!(
        answer["result"]["status"]["state"].as_str(),
        Some("auth-required"),
        "expected the pending-approval refusal for an unconsented caller: {answer}"
    );
    scenario.assert_nothing_admitted("A2A message/send");

    scenario.attach_writer().await;
    scenario.control_and_stop(control_prompt).await;
    scenario.assert_only_control_recorded(control_prompt, &[denied_prompt]);
}
