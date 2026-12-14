//! Story 22.5 (row 5r) — the real-binary storage-failure witness of the attached effort
//! capability, through the real `rustain daemon start --foreground` and the real `rustain daemon attach --plain` against a
//! recording loopback Anthropic stub, in the operator-config layout of D-106/D-107 (created
//! config dir holding a `config.toml`, under the real home, outside the tool-writable roots).
//!
//! * AC2 failure path: a REAL storage failure (the conversation's directory made read-only, so
//!   the save cannot create its file) answers `AppliedUnsaved`, shown by the attached client as
//!   `NOT saved`, while the effort still applies to the next turn; the writable control answers
//!   `Applied`.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::common::daemon_proc::{
    DaemonProc, Env, PlainAttach, Reply, Stub, poll_until, spawn_daemon_ready,
};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(120);
const EXIT: Duration = Duration::from_secs(30);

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

/// The effort the request carries on the wire: `output_config.effort`, else the manual budget.
fn wire_effort(request: &Value) -> String {
    match request["output_config"]["effort"].as_str() {
        Some(effort) => effort.to_owned(),
        None => match request["thinking"]["type"].as_str() {
            Some("enabled") => format!("budget:{}", request["thinking"]["budget_tokens"]),
            Some(other) => other.to_owned(),
            None => "none".to_owned(),
        },
    }
}

async fn stop(env: &Env, daemon: &mut DaemonProc) {
    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
}

fn effective_uid_is_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .is_some_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "0")
}

/// Directories under `root` that directly hold a file whose bytes contain `needle`.
fn dirs_holding(root: &Path, needle: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut holds = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            dirs_holding(&path, needle, out);
        } else if meta.is_file()
            && std::fs::read(&path)
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
        {
            holds = true;
        }
    }
    if holds {
        out.push(root.to_owned());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story22_5_a_real_storage_failure_answers_applied_unsaved_and_it_is_shown() {
    assert!(
        !effective_uid_is_root(),
        "directory modes do not bind root: this witness cannot run as root"
    );
    let stub = Stub::start().await;
    stub.script(0, Reply::text("T225-SAVED-TURN\n"));
    stub.script(1, Reply::text("T225-NEXT-TURN\n"));
    let env = Env::new(&stub);
    let mut daemon = spawn_daemon_ready(&env, "coding", START).await;
    let mut attach = PlainAttach::spawn(&env);
    expect_line(&attach, "attached (writer)").await;

    // A first turn creates the conversation's files.
    attach.send_line("T225-STORE-MARK");
    expect_line(&attach, "T225-SAVED-TURN").await;
    let mut stores = Vec::new();
    poll_until(TURN, "the conversation saved to the store", || {
        stores.clear();
        dirs_holding(&env.data_dir, "T225-STORE-MARK", &mut stores);
        (!stores.is_empty()).then_some(())
    })
    .await;

    // Control: with a writable store the answer is a plain `Applied`.
    attach.send_line("/effort low");
    let applied = expect_line(&attach, "Effort set for the next turn").await;
    assert!(!applied.contains("NOT saved"), "{applied}");

    // Real failure: the directories that hold the conversation can no longer take a new file.
    let restore: Vec<(PathBuf, u32)> = stores
        .iter()
        .map(|dir| {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            (dir.clone(), mode)
        })
        .collect();
    for (dir, _) in &restore {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    }
    attach.send_line("/effort high");
    let unsaved = attach
        .wait_for_line(|line| line.contains("NOT saved"), TURN)
        .await;
    for (dir, mode) in &restore {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*mode & 0o7777));
    }
    let unsaved = unsaved.unwrap_or_else(|| {
        panic!(
            "the failed save was not reported as NOT saved\n{}",
            attach.proc.diagnostics()
        )
    });
    assert!(
        unsaved.contains("requested high"),
        "the view still names the applied value: {unsaved}"
    );

    // The effort did apply to the next turn despite the failed save.
    attach.send_line("T225-NEXT");
    expect_line(&attach, "T225-NEXT-TURN").await;
    let requests = stub.requests();
    assert_eq!(wire_effort(&requests[1]), "high");

    attach.close_stdin();
    attach.proc.wait_exit(EXIT).await;
    stop(&env, &mut daemon).await;
}
