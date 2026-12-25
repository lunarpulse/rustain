//! Story 27.5 — one conversation receiver serves every session, against the real
//! `rustain daemon start --foreground`.
//!
//! The writer's held-message frame is the observable: a daemon with a receiver answers the
//! list (empty), a daemon without one refuses it exactly as before.
//!
//! * local sessions only: one receiver, the held surface, the first-start marker, and no
//!   sender record, peer identity or paired listener; `sessions list` still works;
//! * neither on: no receiver (every conversation frame is refused as before) and no
//!   conversation directory;
//! * an invalid conversation table with local sessions on: no receiver for any kind.
//!
//! "Both on" cannot be shown here: no front door can hand a real daemon a local item before
//! 27.1, so it runs through the daemon's own composition in
//! `daemon::conversation_compose::tests`.

#![cfg(target_os = "linux")]

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use rustain::adapters::daemon::protocol::{
    AttachMode, ClientFrame, ConnectionTier, DaemonFrame, HeldPeerAction, HeldPeerOutcome,
    answer_attach_challenge, read_frame, write_frame,
};
use rustain::adapters::rap::AgentSigner;
use tokio::net::UnixStream;

use crate::common::daemon_proc::{Env, Stub, profile_toml, spawn_daemon_ready};

const START: Duration = Duration::from_secs(60);
const EXIT: Duration = Duration::from_secs(30);
const CLI: Duration = Duration::from_secs(30);
const FRAME: Duration = Duration::from_secs(30);

fn opted_in(stub: &Stub, xdg: &Path) -> Env {
    let mut env = Env::new(stub);
    env.set_extra_env("RUSTAIN_LOCAL_SESSIONS", "1");
    env.set_extra_env("XDG_RUNTIME_DIR", xdg.to_str().unwrap());
    env
}

fn xdg() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("s275-")
        .tempdir_in("/tmp")
        .unwrap()
}

/// What the daemon answers the current writer when it asks for the held messages.
async fn held_list(env: &Env) -> HeldPeerOutcome {
    let record: toml::Value =
        toml::from_str(&std::fs::read_to_string(env.pid_path()).expect("pid file")).unwrap();
    let socket = record["socket_path"].as_str().expect("socket path");
    let mut stream = UnixStream::connect(socket).await.expect("connect daemon");
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[91; 32]));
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
    tokio::time::timeout(FRAME, async {
        let mut writer = false;
        loop {
            match read_frame::<_, DaemonFrame>(&mut stream)
                .await
                .expect("decode daemon frame")
                .expect("connection open")
            {
                DaemonFrame::AttachAck { granted_mode, .. } => {
                    assert_eq!(granted_mode, AttachMode::ReadWrite, "the writer");
                    writer = true;
                    write_frame(
                        &mut stream,
                        &ClientFrame::HeldPeerMessages {
                            action: HeldPeerAction::List,
                        },
                    )
                    .await
                    .expect("ask for the held messages");
                }
                DaemonFrame::HeldPeerMessages { outcome } => {
                    assert!(writer, "answered before the attach");
                    return outcome;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the daemon answers the held-message frame")
}

fn conversation_dir(env: &Env) -> std::path::PathBuf {
    env.data_dir.join("conversation")
}

fn entries(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story27_5_local_sessions_alone_compose_one_receiver_and_no_peer_machinery() {
    let xdg = xdg();
    let stub = Stub::start().await;
    let env = opted_in(&stub, xdg.path());
    let mut daemon = spawn_daemon_ready(&env, "coding", START).await;

    // One receiver: its writer surface answers, with nothing held.
    match held_list(&env).await {
        HeldPeerOutcome::Items { items } => assert!(items.is_empty(), "{items:?}"),
        other => panic!("a receiver answers the held list, got {other:?}"),
    }
    // The first-start marker, the scope the registration names and the one sender record
    // directory that scope owns; no peer identity, no paired listener configuration.
    let conversation = entries(&conversation_dir(&env));
    let records: Vec<&String> = conversation
        .iter()
        .filter(|name| *name != "scopes" && *name != "started")
        .collect();
    assert_eq!(conversation.len(), 3, "{conversation:?}");
    assert!(conversation.contains("scopes") && conversation.contains("started"));
    let [record] = records.as_slice() else {
        panic!("exactly one record directory: {conversation:?}");
    };
    assert!(
        record.len() == 32 && record.bytes().all(|b| b.is_ascii_hexdigit()),
        "named by the scope ID: {record}"
    );
    assert!(!env.data_dir.join("peer-identity.pkcs8.der").exists());
    assert!(!env.workspace.join(".rustain").join("p2p.json").exists());
    // Discovery is unaffected.
    let listed = env.run(&["sessions", "list", "--json"], CLI).await;
    assert_eq!(listed.code(), Some(0), "{listed:?}");
    let value: serde_json::Value = serde_json::from_str(listed.stdout.trim()).unwrap();
    assert!(value["complete"].as_bool().unwrap());
    assert_eq!(value["sessions"].as_array().unwrap().len(), 1, "{value}");

    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "{stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story27_5_a_daemon_with_no_opt_in_composes_no_receiver() {
    let stub = Stub::start().await;
    let env = Env::new(&stub);
    let mut daemon = spawn_daemon_ready(&env, "coding", START).await;

    match held_list(&env).await {
        HeldPeerOutcome::Refused { reason } => {
            assert_eq!(reason, "This daemon holds no peer conversation.");
        }
        other => panic!("no receiver: the frame is refused as before, got {other:?}"),
    }
    assert!(
        !conversation_dir(&env).exists(),
        "no first-start marker without a receiver"
    );

    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "{stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story27_5_an_invalid_conversation_table_composes_no_receiver_for_any_kind() {
    let xdg = xdg();
    let stub = Stub::start().await;
    let env = opted_in(&stub, xdg.path());
    env.write_profile(
        "badconv",
        &format!(
            "{}\n[tools.config.conversation]\nenabled = true\nunknown_key = 1\n",
            profile_toml("badconv", "coding", None)
        ),
    );
    let mut daemon = spawn_daemon_ready(&env, "badconv", START).await;

    match held_list(&env).await {
        HeldPeerOutcome::Refused { reason } => {
            assert_eq!(reason, "This daemon holds no peer conversation.");
        }
        other => panic!("an invalid table composes nothing, got {other:?}"),
    }
    // The registration names a scope; no receiver means no first-start marker beside it.
    assert_eq!(
        entries(&conversation_dir(&env)),
        BTreeSet::from(["scopes".to_owned()])
    );
    // Local sessions themselves are unaffected by a conversation table.
    let listed = env.run(&["sessions", "list", "--json"], CLI).await;
    assert_eq!(listed.code(), Some(0), "{listed:?}");

    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "{stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
}
