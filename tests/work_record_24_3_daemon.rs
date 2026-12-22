//! Story 24.3, daemon surface: a real `rustain daemon start --foreground` and a signed
//! attachment; the attached writer's turn leaves one work record naming the daemon surface.
#![cfg(all(unix, target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use rustain::adapters::daemon::protocol::{
    AttachMode, ClientFrame, ConnectionTier, DaemonFrame, answer_attach_challenge, read_frame,
    write_frame,
};
use rustain::adapters::rap::IdentityKeyStore;
use rustain::domain::models::StreamChunk;
use rustain::domain::models::work_record as wr;
use rustain::infrastructure::paths::workspace_hash;
use rustain::infrastructure::runtime::event_bus::RawEventKind;
use tokio::net::UnixStream;

use crate::common::daemon_proc::{DaemonProc, Env, Reply, Stub};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(90);

async fn attach(env: &Env) -> UnixStream {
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

fn record_files(data: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "work-record") {
                    out.extend(
                        std::fs::read_dir(&path)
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

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_attached_turn_leaves_one_begin_and_one_end() {
    let stub = Stub::start().await;
    let env = Env::new(&stub);
    let exe_dir = env.home.join("bin");
    std::fs::create_dir_all(&exe_dir).unwrap();
    let exe = exe_dir.join("rustain");
    std::fs::copy(env!("CARGO_BIN_EXE_rustain"), &exe).unwrap();
    stub.script(0, Reply::text("daemon answer"));
    let mut daemon = DaemonProc {
        proc: env.spawn_exe(&exe, &["daemon", "start", "--foreground"]),
    };
    daemon.wait_ready(&env, START).await;
    let mut writer = attach(&env).await;
    write_frame(
        &mut writer,
        &ClientFrame::UserMessage {
            text: "hello daemon".to_owned(),
            images: vec![],
        },
    )
    .await
    .unwrap();
    let end = tokio::time::Instant::now() + TURN;
    let mut text = String::new();
    let mut completes = 0;
    while completes == 0 {
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        let frame = tokio::time::timeout(left, read_frame::<_, DaemonFrame>(&mut writer))
            .await
            .expect("timed out waiting for the turn")
            .expect("decode frame")
            .expect("daemon closed the attachment");
        if let DaemonFrame::Event(event) = frame {
            match &event.kind {
                RawEventKind::Provider(StreamChunk::Text { content, .. }) => text.push_str(content),
                RawEventKind::Provider(StreamChunk::TurnComplete { .. }) => completes += 1,
                _ => {}
            }
        }
    }
    assert!(text.contains("daemon answer"), "{text}");
    // The record is read at the moment the terminal arrived, before any shutdown: the final
    // completion is published only once `end` is durable.
    let files = record_files(&env.data_dir);
    assert_eq!(
        files.len(),
        1,
        "exactly one record for the one turn: {files:?}"
    );
    let record = wr::read(&std::fs::read(&files[0]).unwrap()).unwrap();
    drop(writer);
    let _ = env.daemon_stop().await;
    daemon.proc.wait_exit(Duration::from_secs(30)).await;
    assert_eq!(record.frames.first().map(|f| f.body.kind()), Some("begin"));
    assert_eq!(record.frames.last().map(|f| f.body.kind()), Some("end"));
    assert_eq!(record.begin().unwrap().agent.surface, wr::Surface::Daemon);
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
}
