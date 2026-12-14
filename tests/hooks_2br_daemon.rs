//! Story 23.2b remainder (2br), daemon surface: a real `rustain daemon start --foreground`, a
//! signed attachment, the operator's per-user `hooks.toml` and the real confined runner.
//!
//! Covered: an attached writer's failed assertion is repaired once and the stored history carries
//! the labelled feedback; the writer's `InterruptTurn` stops a running check's tree before the
//! terminal; a read-only attachment cannot start a turn, so no check runs for it.
//!
//! Not covered: unattended turns (cron, channel, peer, A2A) are hook-free by construction
//! (`attended` is set only for the operator turn) but no test starts one, since a channel or peer
//! turn needs a real transport.
#![cfg(all(unix, target_os = "linux", feature = "sandbox"))]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustain::adapters::daemon::protocol::{
    AttachMode, ClientFrame, ConnectionTier, DaemonFrame, TurnGeneration, answer_attach_challenge,
    read_frame, write_frame,
};
use rustain::adapters::rap::IdentityKeyStore;
use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use rustain::domain::models::StreamChunk;
use rustain::infrastructure::paths::workspace_hash;
use rustain::infrastructure::runtime::event_bus::RawEventKind;
use serde_json::json;
use tokio::net::UnixStream;

use crate::common::daemon_proc::{DaemonProc, Env, Reply, Stub};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(90);

async fn attach(env: &Env, read_only: bool) -> UnixStream {
    let socket = env
        .data_dir
        .join("daemons")
        .join(format!("{}.sock", workspace_hash(&env.workspace)));
    let end = tokio::time::Instant::now() + START;
    let mut stream = loop {
        match UnixStream::connect(&socket).await {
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
            read_only,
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
        Some(DaemonFrame::AttachAck { granted_mode, .. }) => assert_eq!(
            granted_mode,
            if read_only {
                AttachMode::ReadOnly
            } else {
                AttachMode::ReadWrite
            }
        ),
        other => panic!("AttachAck expected, got {other:?}"),
    }
    stream
}

#[derive(Default)]
struct Seen {
    text: String,
    notices: Vec<String>,
    generation: Option<TurnGeneration>,
    completes: usize,
}

/// Read frames (answering tool approvals) until `done`.
async fn read_until(stream: &mut UnixStream, seen: &mut Seen, done: impl Fn(&Seen) -> bool) {
    let end = tokio::time::Instant::now() + TURN;
    while !done(seen) {
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        let frame = tokio::time::timeout(left, read_frame::<_, DaemonFrame>(stream))
            .await
            .unwrap_or_else(|_| {
                panic!("timed out: text={:?} notices={:?}", seen.text, seen.notices)
            })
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
            DaemonFrame::ActiveTurn { generation } => {
                if generation.is_some() {
                    seen.generation = generation;
                }
            }
            DaemonFrame::Event(event) => match &event.kind {
                RawEventKind::Provider(StreamChunk::Text { content, .. }) => {
                    seen.text.push_str(content)
                }
                RawEventKind::Provider(StreamChunk::TurnComplete { .. }) => seen.completes += 1,
                RawEventKind::SystemNotice { message, .. } => seen.notices.push(message.clone()),
                _ => {}
            },
            _ => {}
        }
    }
}

struct Fx {
    stub: Stub,
    env: Env,
    exe: PathBuf,
}

impl Fx {
    async fn new() -> Self {
        let stub = Stub::start().await;
        let env = Env::new(&stub);
        let bin = env.home.join("bin");
        std::fs::create_dir_all(env.home.join(".config/rustain")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        for dir in [
            &bin,
            &env.home.join(".config"),
            &env.home.join(".config/rustain"),
        ] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let exe = bin.join("rustain");
        std::fs::copy(env!("CARGO_BIN_EXE_rustain"), &exe).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { stub, env, exe }
    }

    fn register(&self, toml: &str) {
        let file = self.env.home.join(".config/rustain/hooks.toml");
        std::fs::write(&file, toml).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    async fn daemon(&self) -> DaemonProc {
        let mut daemon = DaemonProc {
            proc: self
                .env
                .spawn_exe(&self.exe, &["daemon", "start", "--foreground"]),
        };
        daemon.wait_ready(&self.env, START).await;
        daemon
    }

    async fn stop(&self, mut daemon: DaemonProc) {
        let _ = self.env.daemon_stop().await;
        daemon.proc.wait_exit(Duration::from_secs(30)).await;
    }
}

fn user(text: &str) -> ClientFrame {
    ClientFrame::UserMessage {
        text: text.to_owned(),
        images: vec![],
    }
}

fn pid_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    unsafe { libc::kill(pid, 0) != 0 }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attached_writers_failed_assertion_is_repaired_once_and_the_history_carries_the_feedback()
 {
    if !require_landlock("daemon_hooks_repair", MIN_ABI) || !Path::new("/usr/bin/jq").exists() {
        return;
    }
    let fx = Fx::new().await;
    let fix = fx.env.workspace.join("price.jq");
    std::fs::write(&fix, ".price + .qty\n").unwrap();
    fx.stub.script(0, Reply::text("first try"));
    fx.stub.script(
        1,
        Reply::tool_use(
            "c1",
            "Write",
            &json!({"file_path": fix, "content": ".price * .qty\n"}),
        ),
    );
    fx.stub.script(2, Reply::text("fixed it"));
    fx.register(&format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"__hook-driver\", \"price-jq\", \"/usr/bin/jq\"]\n\
         read_paths = [\"/usr\"]\nresult_protocol = \"driver-v1\"\n",
        fx.exe.display()
    ));
    let daemon = fx.daemon().await;
    let mut writer = attach(&fx.env, false).await;
    write_frame(&mut writer, &user("make the price multiply"))
        .await
        .unwrap();
    let mut seen = Seen::default();
    read_until(&mut writer, &mut seen, |s| {
        s.text.contains("fixed it") && s.completes >= 1
    })
    .await;
    assert_eq!(std::fs::read_to_string(&fix).unwrap(), ".price * .qty\n");
    let requests = fx.stub.requests();
    assert_eq!(
        requests.len(),
        3,
        "first try, the one repair, the continuation"
    );
    let repair = requests[1].to_string();
    assert!(
        repair.contains("[Untrusted output of the operator's end-of-turn check]")
            && repair.contains("produced 5"),
        "{repair}"
    );
    assert!(
        seen.notices
            .iter()
            .any(|m| m.contains("asking the agent to repair it once")),
        "{:?}",
        seen.notices
    );
    drop(writer);
    fx.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupting_the_writers_turn_during_a_stop_check_stops_its_tree_before_the_terminal() {
    if !require_landlock("daemon_hooks_interrupt", MIN_ABI) {
        return;
    }
    let fx = Fx::new().await;
    fx.stub.script(0, Reply::text("the answer"));
    fx.register(&format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", \"sleep 600 & echo $! > child.pid; echo ready > ready.txt; wait\"]\nread_paths = [\"/usr\"]\n",
        std::fs::canonicalize("/usr/bin/sh").unwrap().display()
    ));
    let daemon = fx.daemon().await;
    let mut writer = attach(&fx.env, false).await;
    write_frame(&mut writer, &user("answer")).await.unwrap();
    let mut seen = Seen::default();
    let ws = fx.env.workspace.clone();
    // The writer is told the active turn as soon as it starts; then the check is polled for
    // on disk (no frame arrives while it runs).
    read_until(&mut writer, &mut seen, |s| s.generation.is_some()).await;
    for _ in 0..3000 {
        if ws.join("ready.txt").exists()
            && std::fs::read_to_string(ws.join("child.pid"))
                .is_ok_and(|t| t.trim().parse::<i32>().is_ok())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let descendant: i32 = std::fs::read_to_string(ws.join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!pid_gone(descendant));
    let generation = seen
        .generation
        .expect("the writer was told the active turn");
    write_frame(&mut writer, &ClientFrame::InterruptTurn { generation })
        .await
        .unwrap();
    read_until(&mut writer, &mut seen, |s| s.completes >= 1).await;
    assert!(
        pid_gone(descendant),
        "the check's descendant must be gone when the terminal is seen"
    );
    drop(writer);
    fx.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_attachment_cannot_start_a_turn_so_no_check_runs_for_it() {
    if !require_landlock("daemon_hooks_read_only", MIN_ABI) {
        return;
    }
    let fx = Fx::new().await;
    fx.register(&format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", \"echo ran > ran.txt\"]\nread_paths = [\"/usr\"]\n",
        std::fs::canonicalize("/usr/bin/sh").unwrap().display()
    ));
    let daemon = fx.daemon().await;
    let mut reader = attach(&fx.env, true).await;
    write_frame(&mut reader, &user("hello")).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!fx.env.workspace.join("ran.txt").exists());
    assert!(
        fx.stub.requests().is_empty(),
        "no provider request from a read-only attachment"
    );
    drop(reader);
    fx.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_stop_joins_a_running_checks_process_group_before_it_reports_stopped() {
    if !require_landlock("daemon_hooks_stop", MIN_ABI) {
        return;
    }
    let fx = Fx::new().await;
    fx.stub.script(0, Reply::text("the answer"));
    // A descendant that keeps writing the workspace for as long as it lives.
    fx.register(&format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", \"(while :; do echo x >> late.txt; sleep 0.05; done) & echo $! > child.pid; echo ready > ready.txt; wait\"]\nread_paths = [\"/usr\"]\n",
        std::fs::canonicalize("/usr/bin/sh").unwrap().display()
    ));
    let daemon = fx.daemon().await;
    let mut writer = attach(&fx.env, false).await;
    write_frame(&mut writer, &user("answer")).await.unwrap();
    let mut seen = Seen::default();
    read_until(&mut writer, &mut seen, |s| s.generation.is_some()).await;
    let ws = fx.env.workspace.clone();
    for _ in 0..3000 {
        if ws.join("ready.txt").exists()
            && std::fs::read_to_string(ws.join("child.pid"))
                .is_ok_and(|t| t.trim().parse::<i32>().is_ok())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let descendant: i32 = std::fs::read_to_string(ws.join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!pid_gone(descendant), "the descendant runs before the stop");
    drop(writer);
    fx.stop(daemon).await;
    // `daemon stop` has returned and the daemon has exited: nothing of the check may remain.
    assert!(
        pid_gone(descendant),
        "the descendant outlived the daemon stop"
    );
    let size = std::fs::metadata(ws.join("late.txt")).unwrap().len();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        std::fs::metadata(ws.join("late.txt")).unwrap().len(),
        size,
        "nothing writes the workspace after the stop"
    );
}

const LOOPING_CHECK: &str = "echo run >> runs.log; (while :; do echo x >> late.txt; sleep 0.05; done) & echo $! > child.pid; echo ready > ready.txt; wait";

async fn started(ws: &Path) -> i32 {
    for _ in 0..3000 {
        if ws.join("ready.txt").exists()
            && let Ok(text) = std::fs::read_to_string(ws.join("child.pid"))
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the check never started");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_queued_behind_the_running_one_cannot_start_a_check_once_the_stop_began() {
    if !require_landlock("daemon_hooks_stop_queue", MIN_ABI) {
        return;
    }
    let fx = Fx::new().await;
    fx.stub.script(0, Reply::text("first"));
    fx.stub.script(1, Reply::text("second"));
    fx.register(&format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", {LOOPING_CHECK:?}]\nread_paths = [\"/usr\"]\n",
        std::fs::canonicalize("/usr/bin/sh").unwrap().display()
    ));
    let daemon = fx.daemon().await;
    let mut writer = attach(&fx.env, false).await;
    write_frame(&mut writer, &user("one")).await.unwrap();
    let mut seen = Seen::default();
    read_until(&mut writer, &mut seen, |s| s.generation.is_some()).await;
    let ws = fx.env.workspace.clone();
    let descendant = started(&ws).await;
    // The second message waits in the writer FIFO behind the running turn.
    write_frame(&mut writer, &user("two")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(writer);
    fx.stop(daemon).await;
    assert!(pid_gone(descendant));
    assert_eq!(
        std::fs::read_to_string(ws.join("runs.log"))
            .unwrap()
            .lines()
            .count(),
        1,
        "a check was started after the stop began"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_racing_daemon_stop_still_returns_stop_only_after_the_tree_is_gone() {
    if !require_landlock("daemon_hooks_stop_race", MIN_ABI) {
        return;
    }
    let fx = Fx::new().await;
    fx.stub.script(0, Reply::text("first"));
    fx.register(&format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", {LOOPING_CHECK:?}]\nread_paths = [\"/usr\"]\n",
        std::fs::canonicalize("/usr/bin/sh").unwrap().display()
    ));
    let daemon = fx.daemon().await;
    let mut writer = attach(&fx.env, false).await;
    write_frame(&mut writer, &user("one")).await.unwrap();
    let mut seen = Seen::default();
    read_until(&mut writer, &mut seen, |s| s.generation.is_some()).await;
    let ws = fx.env.workspace.clone();
    let descendant = started(&ws).await;
    let generation = seen.generation.unwrap();
    write_frame(&mut writer, &ClientFrame::InterruptTurn { generation })
        .await
        .unwrap();
    drop(writer);
    fx.stop(daemon).await;
    assert!(
        pid_gone(descendant),
        "stop returned while the tree still ran"
    );
    let size = std::fs::metadata(ws.join("late.txt")).unwrap().len();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(std::fs::metadata(ws.join("late.txt")).unwrap().len(), size);
}
