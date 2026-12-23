//! Story 27.1 Task 1 (discovery) — the real `rustain daemon start --foreground` and
//! the real `rustain sessions list` against recording loopback Anthropic stubs.
//!
//! * AC1 default off: a daemon launched without `RUSTAIN_LOCAL_SESSIONS=1`
//!   publishes no registry and the plural list is an empty, complete success.
//! * AC1 live users: two opted-in daemons in different folders are listed from a
//!   third with `sessions list` and `--json`; the real turn owner drives
//!   idle → busy → idle on B alone; detaching B while busy keeps it listed;
//!   stopping B removes it; restarting B gives a new selector; a killed daemon
//!   leaves only an unlisted stale entry; A's model calls `list_sessions`.
//! * AC1/AC2 output: only the allowlisted fields, none of the sentinel paths, the
//!   API key or the socket name; registry directory 0700, files and socket 0600.
//!
//! Isolation follows `tests/common/daemon_proc.rs`: per-child environments, no
//! mutation of the test process's own, condition polls with deadlines.

#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common::daemon_proc::{Env, PlainAttach, Reply, STUB_API_KEY, Stub, spawn_daemon_ready};

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(120);
const EXIT: Duration = Duration::from_secs(30);
const CLI: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    selector: String,
    state: String,
}

fn opted_in(stub: &Stub, xdg: &Path) -> Env {
    let mut env = Env::new(stub);
    env.set_extra_env("RUSTAIN_LOCAL_SESSIONS", "1");
    env.set_extra_env("XDG_RUNTIME_DIR", xdg.to_str().unwrap());
    env
}

fn bystander(stub: &Stub, xdg: &Path) -> Env {
    let mut env = Env::new(stub);
    env.set_extra_env("XDG_RUNTIME_DIR", xdg.to_str().unwrap());
    env
}

async fn list_json(env: &Env) -> (Vec<Row>, bool, String) {
    let finished = env.run(&["sessions", "list", "--json"], CLI).await;
    let value: Value = serde_json::from_str(finished.stdout.trim())
        .unwrap_or_else(|error| panic!("sessions list --json: {error}\n{finished:?}"));
    let rows = value["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|row| Row {
            selector: row["selector"].as_str().expect("selector").to_owned(),
            state: row["state"].as_str().expect("state").to_owned(),
        })
        .collect();
    let complete = value["complete"].as_bool().expect("complete flag");
    (rows, complete, finished.stdout)
}

async fn wait_rows(env: &Env, what: &str, want: impl Fn(&[Row]) -> bool) -> Vec<Row> {
    let end = Instant::now() + TURN;
    loop {
        let (rows, _, _) = list_json(env).await;
        if want(&rows) {
            return rows;
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for {what}: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story27_1_an_ordinary_daemon_publishes_nothing_and_the_plural_list_is_empty() {
    let xdg = tempfile::Builder::new()
        .prefix("s271-")
        .tempdir_in("/tmp")
        .unwrap();
    let stub = Stub::start().await;
    let env = bystander(&stub, xdg.path());
    let mut daemon = spawn_daemon_ready(&env, "coding", START).await;

    assert!(
        !xdg.path().join("rustain").exists(),
        "an ordinary daemon publishes no registration and creates no registry"
    );
    let listed = env.run(&["sessions", "list"], CLI).await;
    assert_eq!(listed.code(), Some(0), "{listed:?}");
    assert_eq!(listed.stdout.trim(), "No live sessions.");
    let (rows, complete, _) = list_json(&env).await;
    assert!(rows.is_empty() && complete);
    assert!(
        !xdg.path().join("rustain").exists(),
        "listing never creates the registry"
    );
    let saved = env.run(&["session", "list"], CLI).await;
    assert_eq!(
        saved.code(),
        Some(0),
        "singular `session list` is unchanged: {saved:?}"
    );

    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "{stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story27_1_opted_in_daemons_are_discovered_live_and_withdraw_on_exit() {
    let xdg = tempfile::Builder::new()
        .prefix("s271-")
        .tempdir_in("/tmp")
        .unwrap();
    let registry = xdg.path().join("rustain").join("sessions");

    let stub_a = Stub::start().await;
    stub_a.script(0, Reply::tool_use("t-list", "list_sessions", &json!({})));
    stub_a.script(1, Reply::text("S271-A-SAW-THEM\n"));
    let stub_b = Stub::start().await;
    let (held, release) = Reply::text("S271-B-DONE\n").held();
    stub_b.script(0, held);
    let stub_c = Stub::start().await;

    let env_a = opted_in(&stub_a, xdg.path());
    let env_b = opted_in(&stub_b, xdg.path());
    let env_c = bystander(&stub_c, xdg.path());
    let mut daemon_a = spawn_daemon_ready(&env_a, "coding", START).await;
    let mut daemon_b = spawn_daemon_ready(&env_b, "coding", START).await;

    // Both are visible from a third folder, as text and JSON, with no pairing.
    let (rows, complete, json_out) = list_json(&env_c).await;
    assert!(complete);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_ne!(rows[0].selector, rows[1].selector);
    assert!(rows.iter().all(|row| row.state == "idle"), "{rows:?}");
    let text = env_c.run(&["sessions", "list"], CLI).await;
    assert_eq!(text.code(), Some(0), "{text:?}");
    for row in &rows {
        assert!(
            text.stdout.contains(&format!("{}  idle", row.selector)),
            "{}",
            text.stdout
        );
    }
    assert!(
        stub_c.requests().is_empty(),
        "listing makes no provider call"
    );

    // Only the allowlisted fields, and none of the sentinels.
    for output in [
        json_out.as_str(),
        text.stdout.as_str(),
        text.stderr.as_str(),
    ] {
        for secret in [
            env_b.workspace.to_str().unwrap(),
            env_b.data_dir.to_str().unwrap(),
            xdg.path().to_str().unwrap(),
            STUB_API_KEY,
            "mesh.sock",
            "token",
        ] {
            assert!(
                !output.contains(secret),
                "{secret:?} leaked into {output:?}"
            );
        }
    }
    let parsed: Value = serde_json::from_str(json_out.trim()).unwrap();
    for row in parsed["sessions"].as_array().unwrap() {
        let mut fields: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort();
        assert_eq!(fields, ["selector", "state"]);
    }

    // Permissions: directories 0700, descriptor, token and socket 0600.
    assert_eq!(mode(&registry), 0o700);
    let entries: Vec<_> = std::fs::read_dir(&registry)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(entries.len(), 2);
    for entry in &entries {
        assert_eq!(mode(entry), 0o700);
        for file in ["registration.json", "token", "mesh.sock", "lock"] {
            assert_eq!(mode(&entry.join(file)), 0o600, "{file}");
        }
    }

    // B's real turn owner: idle -> busy (a held provider request) -> idle.
    let mut attach_b = PlainAttach::spawn(&env_b);
    expect_line(&attach_b, "attached (writer)").await;
    attach_b.send_line("S271-B-QUESTION");
    stub_b.wait_for_requests(1, TURN).await;
    let busy = wait_rows(&env_c, "exactly B busy", |rows| {
        rows.iter().filter(|row| row.state == "busy").count() == 1
    })
    .await;
    let b_selector = busy
        .iter()
        .find(|row| row.state == "busy")
        .unwrap()
        .selector
        .clone();
    let a_selector = busy
        .iter()
        .find(|row| row.state == "idle")
        .unwrap()
        .selector
        .clone();

    // Detaching B while busy keeps it listed, still busy.
    attach_b.close_stdin();
    attach_b.proc.wait_exit(EXIT).await;
    let (still, _, _) = list_json(&env_c).await;
    assert!(
        still.contains(&Row {
            selector: b_selector.clone(),
            state: "busy".into()
        }),
        "{still:?}"
    );
    release.release();
    wait_rows(&env_c, "B idle again", |rows| {
        rows.len() == 2 && rows.iter().all(|row| row.state == "idle")
    })
    .await;

    // A's model discovers both sessions through the registered tool.
    let mut attach_a = PlainAttach::spawn(&env_a);
    expect_line(&attach_a, "attached (writer)").await;
    attach_a.send_line("S271-WHO-IS-THERE");
    expect_line(&attach_a, "S271-A-SAW-THEM").await;
    let second = stub_a.requests()[1].to_string();
    assert!(
        second.contains(&a_selector) && second.contains(&b_selector),
        "the tool result carries both selectors: {second}"
    );
    assert_eq!(
        stub_a.requests().len(),
        2,
        "listing itself calls no provider"
    );
    attach_a.close_stdin();
    attach_a.proc.wait_exit(EXIT).await;

    // Stop B: it disappears even though its saved conversation remains.
    let stopped = env_b.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "{stopped:?}");
    daemon_b.proc.wait_exit(EXIT).await;
    let after_stop = wait_rows(&env_c, "only A", |rows| rows.len() == 1).await;
    assert_eq!(after_stop[0].selector, a_selector);

    // Restart B: the old selector never selects the replacement.
    let mut daemon_b2 = spawn_daemon_ready(&env_b, "coding", START).await;
    let (restarted, _, _) = list_json(&env_c).await;
    assert_eq!(restarted.len(), 2);
    assert!(
        restarted.iter().all(|row| row.selector != b_selector),
        "{restarted:?}"
    );

    // A crash leaves at most an unlisted stale entry.
    daemon_a.proc.child.kill().unwrap();
    daemon_a.proc.wait_exit(EXIT).await;
    let after_crash = wait_rows(&env_c, "A gone after SIGKILL", |rows| rows.len() == 1).await;
    assert!(after_crash.iter().all(|row| row.selector != a_selector));
    let (_, complete, _) = list_json(&env_c).await;
    assert!(
        complete,
        "a stale entry is skipped, not an incomplete listing"
    );
    assert_eq!(
        std::fs::read_dir(&registry)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().path().is_dir())
            .count(),
        2,
        "the crashed daemon's entry stays on disk, unlisted"
    );

    let stopped = env_b.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "{stopped:?}");
    daemon_b2.proc.wait_exit(EXIT).await;
    let (rows, _, _) = list_json(&env_c).await;
    assert!(rows.is_empty(), "{rows:?}");
}
