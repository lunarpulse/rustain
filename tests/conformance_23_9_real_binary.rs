//! Story 23.9 (cross-process mid-turn steering) — the REAL-BINARY witness (plan row 9r,
//! Task 0b).
//!
//! Every test drives the built `rustain daemon start --foreground` and the built
//! `rustain daemon attach --plain` client against a loopback, recording, holdable Anthropic
//! stub (`tests/common/daemon_proc.rs`), in the operator-config layout of D-106/D-107 (a
//! created config dir holding a `config.toml`, under the real home, outside every tool-writable
//! root). Nothing is hand-authored on the wire:
//!
//! * A transparent byte relay is slotted between the real client processes and the real daemon:
//!   the daemon's listening socket is renamed aside and the relay binds the original path, so the
//!   clients connect to it unknowingly and every length-delimited frame is forwarded unchanged
//!   while its boundaries are decoded in memory. Frame bodies of `Steer` / `SteerOutcome` are
//!   the retained fixtures under `tests/fixtures/23_9_wire/` (they carry a request number, a
//!   turn generation, a synthetic sentinel and an outcome; no proof, nonce, identity or path).
//!   Handshake frames are never retained.
//! * The fixtures are compared with what the live binaries produce on every run and decoded with
//!   the production codec types. `RUSTAIN_WRITE_23_9_FIXTURES=1` rewrites them from a run; a
//!   normal run never writes.
//!
//! Proven here, end to end across processes:
//! * a steer typed in the attached writer is queued first, joins the SAME turn's next provider
//!   request exactly once (after the tool result) and is then reported `sent`; the next ordinary
//!   message starts a distinct turn that carries it zero times;
//! * a read-only attachment cannot steer: the real client refuses locally, sends no `Steer`
//!   frame and receives no outcome frame;
//! * a successor writer shown the live generation of a turn it did not start is refused
//!   `wrongOrigin` by the daemon, with no provider effect, and steers its own next turn;
//! * the log-capture sweep: after the daemon stops, the steering text is absent from the daemon's
//!   stdout/stderr, the runtime log (`RUST_LOG=debug`), the trace export, the whole data root
//!   (session store), the workspace, the home, every client's output and every frame any other
//!   connection received, while the positive control shows the provider request carried it.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustain::adapters::daemon::protocol::{ClientFrame, DaemonFrame};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use crate::common::daemon_proc::{DaemonProc, Env, PlainAttach, Reply, Stub, poll_until};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(60);
const EXIT: Duration = Duration::from_secs(30);

const SENTINEL: &str = "T239-STEER-SENTINEL-5b1e";
const ORPHAN_SENTINEL: &str = "T239-ORPHAN-SENTINEL-93cd";
const READ_ONLY_SENTINEL: &str = "T239-READONLY-SENTINEL-77a2";

const FIXTURE_DIR: &str = "tests/fixtures/23_9_wire";

// ───────────────────────────── the transparent relay ─────────────────────────────

#[derive(Clone, Debug)]
struct Captured {
    /// Accept order of the connection at the relay (0 is the first client).
    conn: usize,
    to_daemon: bool,
    /// The four-byte big-endian length prefix as lower-case hex.
    prefix: String,
    body: Value,
}

impl Captured {
    fn variant(&self) -> String {
        match &self.body {
            Value::String(name) => name.clone(),
            Value::Object(map) if map.len() == 1 => map.keys().next().cloned().unwrap_or_default(),
            _ => String::new(),
        }
    }
}

#[derive(Default)]
struct Tap {
    frames: Mutex<Vec<Captured>>,
    conns: Mutex<usize>,
}

struct Relay {
    tap: Arc<Tap>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn pump(
    mut from: tokio::net::unix::OwnedReadHalf,
    mut to: tokio::net::unix::OwnedWriteHalf,
    tap: Arc<Tap>,
    conn: usize,
    to_daemon: bool,
) {
    loop {
        let mut prefix = [0u8; 4];
        if from.read_exact(&mut prefix).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(prefix) as usize;
        let mut body = vec![0u8; len];
        if from.read_exact(&mut body).await.is_err() {
            break;
        }
        // Forward first, unchanged; decoding is only a copy for the tap.
        if to.write_all(&prefix).await.is_err() || to.write_all(&body).await.is_err() {
            break;
        }
        let value: Value = serde_json::from_slice(&body).expect("every frame body is JSON");
        tap.frames.lock().unwrap().push(Captured {
            conn,
            to_daemon,
            prefix: prefix.iter().map(|b| format!("{b:02x}")).collect(),
            body: value,
        });
    }
    let _ = to.shutdown().await;
}

impl Relay {
    /// Slot the relay in front of the running daemon's socket for `env`'s workspace.
    async fn install(env: &Env) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = env.data_dir.join("daemons");
        // Readiness is the pid file, which is written before the socket is bound: poll for
        // the socket (bounded) instead of reading the directory once.
        let end = std::time::Instant::now() + START;
        let socket: PathBuf = loop {
            let found = std::fs::read_dir(&dir).ok().and_then(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .find(|path| path.extension().is_some_and(|ext| ext == "sock"))
            });
            if let Some(socket) = found {
                break socket;
            }
            assert!(
                std::time::Instant::now() < end,
                "the daemon's listening socket"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let aside = socket.with_extension("real");
        std::fs::rename(&socket, &aside).expect("move the daemon socket aside");
        let mode = std::fs::metadata(&aside)
            .expect("socket metadata")
            .permissions()
            .mode();
        let listener = UnixListener::bind(&socket).expect("bind the relay");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(mode & 0o777))
            .expect("copy socket mode");
        let tap = Arc::new(Tap::default());
        let shared = tap.clone();
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(daemon) = UnixStream::connect(&aside).await else {
                    continue;
                };
                let conn = {
                    let mut count = shared.conns.lock().unwrap();
                    *count += 1;
                    *count - 1
                };
                let (client_read, client_write) = client.into_split();
                let (daemon_read, daemon_write) = daemon.into_split();
                tokio::spawn(pump(client_read, daemon_write, shared.clone(), conn, true));
                tokio::spawn(pump(daemon_read, client_write, shared.clone(), conn, false));
            }
        });
        Self { tap, task }
    }

    fn frames(&self) -> Vec<Captured> {
        self.tap.frames.lock().unwrap().clone()
    }

    fn connections(&self) -> usize {
        *self.tap.conns.lock().unwrap()
    }

    /// The generation of the newest non-null `activeTurn` frame this connection was sent.
    fn live_generation(&self, conn: usize) -> Option<u64> {
        self.frames()
            .iter()
            .rev()
            .filter(|f| f.conn == conn && !f.to_daemon && f.variant() == "activeTurn")
            .find_map(|f| f.body["activeTurn"]["generation"].as_u64())
    }

    async fn wait_generation_other_than(&self, conn: usize, previous: Option<u64>) -> u64 {
        poll_until(TURN, "a live generation projected to the client", || {
            self.live_generation(conn).filter(|g| Some(*g) != previous)
        })
        .await
    }
}

// ───────────────────────────── the world ─────────────────────────────

struct World {
    stub: Stub,
    env: Env,
    daemon: DaemonProc,
    relay: Relay,
}

/// The stub and the isolated environment; script the stub before `launch`.
async fn fixture() -> (Stub, Env) {
    let stub = Stub::start().await;
    let mut env = Env::new(&stub);
    // Maximum runtime log detail, so the sweep means something.
    env.set_extra_env("RUST_LOG", "debug");
    // `Glob` is the one read-only built-in the daemon runs without an approval.
    std::fs::write(env.workspace.join("a-file.txt"), "x").expect("workspace file");
    (stub, env)
}

async fn launch(stub: Stub, env: Env) -> World {
    // The trace export is enabled, so the sweep covers it too.
    let mut daemon = DaemonProc {
        proc: env.spawn(
            &["--record-local-traces", "daemon", "start", "--foreground"],
            false,
        ),
    };
    daemon.wait_ready(&env, START).await;
    let relay = Relay::install(&env).await;
    World {
        stub,
        env,
        daemon,
        relay,
    }
}

async fn stop(world: &mut World) {
    let stopped = world.env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    world.daemon.proc.wait_exit(EXIT).await;
}

async fn expect_line(attach: &PlainAttach, needle: &str) -> String {
    attach
        .wait_for_line(|line| line.contains(needle), TURN)
        .await
        .unwrap_or_else(|| {
            panic!(
                "no attach stdout line containing {needle:?}\n{}",
                attach.proc.diagnostics()
            )
        })
}

fn glob_call(id: &str) -> Reply {
    Reply::tool_use(id, "Glob", &json!({"pattern": "*.txt"}))
}

fn occurrences(stub: &Stub, needle: &str) -> Vec<usize> {
    stub.requests()
        .iter()
        .map(|request| request.to_string().matches(needle).count())
        .collect()
}

fn fixture_frames(frames: &[Captured], conn: usize) -> Value {
    Value::Array(
        frames
            .iter()
            .filter(|f| f.conn == conn && matches!(f.variant().as_str(), "steer" | "steerOutcome"))
            .map(|f| {
                json!({
                    "direction": if f.to_daemon { "client->daemon" } else { "daemon->client" },
                    "lengthPrefixHex": f.prefix,
                    "frame": f.body,
                })
            })
            .collect(),
    )
}

/// Compare (or, only on request, rewrite) a retained fixture, then decode every frame with the
/// production codec types and require the canonical re-encoding to equal the captured body.
fn check_fixture(name: &str, live: &Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURE_DIR)
        .join(name);
    if std::env::var_os("RUSTAIN_WRITE_23_9_FIXTURES").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(live).unwrap() + "\n").unwrap();
    }
    let pinned: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("the pinned fixture {} is missing: {e}", path.display())),
    )
    .expect("fixture is JSON");
    assert_eq!(
        &pinned,
        live,
        "the live wire differs from {}",
        path.display()
    );
    for entry in pinned.as_array().unwrap() {
        let body = &entry["frame"];
        let len = serde_json::to_vec(body).unwrap().len() as u32;
        assert_eq!(
            entry["lengthPrefixHex"].as_str().unwrap(),
            len.to_be_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "the prefix is the body length"
        );
        if entry["direction"] == "client->daemon" {
            let frame: ClientFrame =
                serde_json::from_value(body.clone()).expect("production decode");
            assert_eq!(&serde_json::to_value(&frame).unwrap(), body);
        } else {
            let frame: DaemonFrame =
                serde_json::from_value(body.clone()).expect("production decode");
            assert_eq!(&serde_json::to_value(&frame).unwrap(), body);
        }
    }
}

/// Every regular file under `root`, read whole.
fn files_under(root: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            files_under(&path, out);
        } else if meta.is_file() {
            if let Ok(bytes) = std::fs::read(&path) {
                out.push((path, bytes));
            }
        }
    }
}

/// The log-capture sweep. Returns how many files were searched.
fn sweep_for_absence(world: &World, clients: &[&PlainAttach], needles: &[&str]) -> usize {
    let mut files = Vec::new();
    for root in [&world.env.data_dir, &world.env.workspace, &world.env.home] {
        files_under(root, &mut files);
    }
    files_under(world.env.log_path.parent().unwrap(), &mut files);
    let mut searched = files.len();
    for (path, bytes) in &files {
        for needle in needles {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "{needle} found in {}",
                path.display()
            );
        }
    }
    let mut texts = vec![
        world.daemon.proc.stdout.text(),
        world.daemon.proc.stderr.text(),
    ];
    for client in clients {
        texts.push(client.proc.stdout.text());
        texts.push(client.proc.stderr.text());
    }
    searched += texts.len();
    for text in texts {
        for needle in needles {
            assert!(!text.contains(needle), "{needle} found in process output");
        }
    }
    searched
}

fn assert_sweep_is_meaningful(world: &World) {
    // The positive controls: the sweep reaches the runtime log, the trace export and the session
    // store, all of which hold other content of these turns.
    let mut files = Vec::new();
    files_under(&world.env.data_dir, &mut files);
    let has = |needle: &str| {
        files
            .iter()
            .any(|(_, bytes)| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
    };
    assert!(
        has("T239-GO"),
        "the session store holds the turn's user message"
    );
    assert!(
        files
            .iter()
            .any(|(path, _)| path.components().any(|c| c.as_os_str() == "traces")),
        "a trace export exists in the swept data root"
    );
    // The runtime log rolls daily (`product.log.<date>`) beside `RUSTAIN_LOG_PATH`.
    let mut beside = Vec::new();
    files_under(world.env.log_path.parent().unwrap(), &mut beside);
    let log_bytes: usize = beside
        .iter()
        .filter(|(path, _)| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("product.log"))
        })
        .map(|(_, bytes)| bytes.len())
        .sum();
    assert!(log_bytes > 0, "the runtime log was written and swept");
}

// ───────────────────────────── the witnesses ─────────────────────────────

/// AC1, AC2 (partly), AC3 (read-only), AC6 and Task 0b: the success path over real processes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story23_9_real_writer_steers_the_same_turn_once_and_the_text_goes_nowhere_else() {
    let (stub, env) = fixture().await;
    let (call, release) = glob_call("toolu_t239_a").held();
    stub.script(0, call);
    stub.script(1, Reply::text("T239-DONE\n"));
    stub.script(2, Reply::text("T239-AFTER\n"));
    let mut w = launch(stub, env).await;

    let mut writer = PlainAttach::spawn(&w.env);
    expect_line(&writer, "attached (writer)").await;
    let mut reader = PlainAttach::spawn(&w.env);
    expect_line(&reader, "read-only").await;
    let (writer_conn, reader_conn) = (0, 1);
    assert_eq!(w.relay.connections(), 2);

    writer.send_line("T239-GO");
    w.stub.wait_for_requests(1, TURN).await;
    let generation = w.relay.wait_generation_other_than(writer_conn, None).await;

    // Typed in the attached writer: queued first, and nothing is delivered yet.
    writer.send_line(&format!("/steer {SENTINEL}"));
    expect_line(&writer, "Steering queued").await;
    assert_eq!(
        occurrences(&w.stub, SENTINEL),
        [0],
        "queued is not delivered"
    );

    // A read-only attachment cannot steer: refused by the real client, nothing on the wire.
    reader.send_line(&format!("/steer {READ_ONLY_SENTINEL}"));
    expect_line(&reader, "Steering needs this writable tab").await;

    release.release();
    expect_line(&writer, "Steering sent").await;
    expect_line(&writer, "T239-DONE").await;
    let requests = w.stub.wait_for_requests(2, TURN).await;
    assert_eq!(
        requests.len(),
        2,
        "one continuation, never a second request"
    );
    assert_eq!(
        occurrences(&w.stub, SENTINEL),
        [0, 1],
        "the continuation carries it once"
    );
    let tail = requests[1]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(tail["role"], "user");
    let blocks = tail["content"].as_array().expect("block content");
    assert_eq!(
        blocks[0]["type"], "tool_result",
        "after the tool result: {tail}"
    );
    assert!(
        blocks[1..].iter().any(
            |b| b["type"] == "text" && b["text"].as_str().is_some_and(|t| t.contains(SENTINEL))
        ),
        "as a user text block: {tail}"
    );

    // The next ordinary message starts a distinct turn that carries it zero times.
    writer.send_line("T239-ORDINARY");
    expect_line(&writer, "T239-AFTER").await;
    assert_eq!(occurrences(&w.stub, SENTINEL), [0, 1, 0]);
    assert_eq!(occurrences(&w.stub, READ_ONLY_SENTINEL), [0, 0, 0]);

    writer.close_stdin();
    reader.close_stdin();
    writer.proc.wait_exit(EXIT).await;
    reader.proc.wait_exit(EXIT).await;
    stop(&mut w).await;

    // The wire, from the real processes.
    let frames = w.relay.frames();
    let reader_steers = frames
        .iter()
        .filter(|f| f.conn == reader_conn && f.to_daemon && f.variant() == "steer")
        .count();
    assert_eq!(reader_steers, 0, "the read-only client sent no Steer frame");
    assert!(
        !frames
            .iter()
            .any(|f| f.conn == reader_conn && f.variant() == "steerOutcome"),
        "outcomes are unicast to the origin"
    );
    for f in &frames {
        let wire = f.body.to_string();
        assert!(!wire.contains(READ_ONLY_SENTINEL));
        if !(f.conn == writer_conn && f.to_daemon && f.variant() == "steer") {
            assert!(
                !wire.contains(SENTINEL),
                "a {} frame carries the text",
                f.variant()
            );
        }
    }
    let live = fixture_frames(&frames, writer_conn);
    assert_eq!(
        live.as_array().unwrap().len(),
        3,
        "steer, queued, sent: {live}"
    );
    assert_eq!(live[0]["frame"]["steer"]["generation"], generation);
    check_fixture("steer_success.json", &live);

    // The log-capture sweep.
    assert_sweep_is_meaningful(&w);
    let searched = sweep_for_absence(&w, &[&writer, &reader], &[SENTINEL, READ_ONLY_SENTINEL]);
    assert!(searched > 10, "the sweep searched {searched} places");
}

/// Wait for a plain attach that holds the writer; a predecessor's release is asynchronous.
async fn successor_writer(world: &World) -> (PlainAttach, usize) {
    for _ in 0..200 {
        let attach = PlainAttach::spawn(&world.env);
        let conn = world.relay.connections();
        let mode = attach
            .wait_for_line(
                |line| line.contains("attached (writer)") || line.contains("read-only"),
                TURN,
            )
            .await
            .expect("the attach announced its mode");
        if mode.contains("attached (writer)") {
            return (attach, conn);
        }
        let mut attach = attach;
        attach.close_stdin();
        attach.proc.wait_exit(EXIT).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no successor writer was granted");
}

/// AC3, AC4 (writer turnover): a successor writer cannot steer a turn it did not start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story23_9_real_successor_writer_cannot_steer_a_turn_it_did_not_start() {
    let (stub, env) = fixture().await;
    let (orphan_call, release_orphan) = glob_call("toolu_t239_o").held();
    let (own_call, release_own) = glob_call("toolu_t239_w").held();
    stub.script(0, orphan_call);
    stub.script(1, Reply::text("T239-ORPHAN-DONE\n"));
    stub.script(2, own_call);
    stub.script(3, Reply::text("T239-OWN-DONE\n"));
    let mut w = launch(stub, env).await;

    let mut first = PlainAttach::spawn(&w.env);
    expect_line(&first, "attached (writer)").await;
    first.send_line("T239-GO");
    w.stub.wait_for_requests(1, TURN).await;
    // The first writer leaves; its turn is still running.
    first.close_stdin();
    first.proc.wait_exit(EXIT).await;

    let (mut second, conn) = successor_writer(&w).await;
    let inherited = w.relay.wait_generation_other_than(conn, None).await;
    second.send_line(&format!("/steer {ORPHAN_SENTINEL}"));
    expect_line(
        &second,
        "Steering refused: the running turn did not start at this terminal",
    )
    .await;
    assert_eq!(
        occurrences(&w.stub, ORPHAN_SENTINEL),
        [0],
        "no provider effect"
    );
    release_orphan.release();
    expect_line(&second, "T239-ORPHAN-DONE").await;
    assert_eq!(
        occurrences(&w.stub, ORPHAN_SENTINEL),
        [0, 0],
        "nothing was queued anywhere"
    );

    // Control: the successor steers its own next turn.
    second.send_line("T239-MINE");
    w.stub.wait_for_requests(3, TURN).await;
    let own = w
        .relay
        .wait_generation_other_than(conn, Some(inherited))
        .await;
    assert_ne!(own, inherited);
    second.send_line(&format!("/steer {SENTINEL}"));
    expect_line(&second, "Steering queued (2)").await;
    release_own.release();
    expect_line(&second, "Steering sent (2)").await;
    expect_line(&second, "T239-OWN-DONE").await;
    assert_eq!(occurrences(&w.stub, SENTINEL), [0, 0, 0, 1]);
    assert_eq!(occurrences(&w.stub, ORPHAN_SENTINEL), [0, 0, 0, 0]);

    second.close_stdin();
    second.proc.wait_exit(EXIT).await;
    stop(&mut w).await;

    let frames = w.relay.frames();
    let live = fixture_frames(&frames, conn);
    // refused (orphan) then queued, sent for the control turn
    assert_eq!(live.as_array().unwrap().len(), 5, "{live}");
    assert_eq!(
        live[1]["frame"]["steerOutcome"]["outcome"],
        json!({"refused": {"reason": "wrongOrigin"}})
    );
    check_fixture("steer_refused_wrong_origin_then_own_turn.json", &live);
    let searched = sweep_for_absence(&w, &[&first, &second], &[ORPHAN_SENTINEL]);
    assert!(searched > 10);
}
