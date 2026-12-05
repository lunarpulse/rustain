//! Story 23-8 W1 (daemon background leg) — a real flagged `rustain daemon start --foreground`
//! runs its real `cron` scheduler from a real `cron.toml` and a profile selecting
//! `[scheduler] adapter = "cron"`. The job fires on its own every second (six-field schedule;
//! no fake clock or origin, no minute wait) against the benign loopback Anthropic stub of
//! `tests/common/daemon_proc.rs`. The cron turn's own distinctive request and its own usage row
//! prove the scheduled job did real provider work; the real trace store then must hold no span
//! for it. A direct `daemon attach --plain` `UserMessage` on the same flagged daemon is the
//! positive control: it records exactly one span in that same store.
//!
//! Limits (stated, not claimed away):
//! * the negative checks run after `daemon stop` has ended the process, so a late write cannot
//!   race them; "never" for a still-running process is not claimed;
//! * the job fires every second until the stop, so the number of cron turns is unbounded by the
//!   test (at least one is required, exact counts are not asserted);
//! * peer and channel origins are not exercised here: an accepted peer turn needs a verified
//!   remote principal and a channel turn needs a real Telegram/Slack provider, neither of which
//!   may be forged or started; those origins are covered by runtime unit tests only.

#![cfg(all(unix, feature = "cron"))]

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::common::daemon_proc::{DaemonProc, Env, PlainAttach, Stub, poll_until, profile_toml};
use crate::common::store_report::store_report;

const START: Duration = Duration::from_secs(60);
const TURN: Duration = Duration::from_secs(60);
const FILES: Duration = Duration::from_secs(30);
const EXIT: Duration = Duration::from_secs(30);

const CRON_MARKER: &str = "T238-CRON-DISTINCT-PROMPT";
const DIRECT_MARKER: &str = "T238-DIRECT-DISTINCT-PROMPT";
/// `cron-<sanitized job name>-<unix>`: the ledger key prefix of every scheduled turn.
const CRON_KEY_PREFIX: &str = "cron-t238-bg-";

/// One complete (LF-terminated) JSONL file per session key under `<data>/<sub>`.
fn read_jsonl_dir(data: &Path, sub: &str) -> Vec<(String, Vec<String>)> {
    let Ok(entries) = std::fs::read_dir(data.join(sub)) else {
        return Vec::new();
    };
    let mut files: Vec<(String, Vec<String>)> = entries
        .map(|entry| entry.expect("read dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("read jsonl file");
            let complete = text.strip_suffix('\n').unwrap_or("");
            let rows = if complete.is_empty() {
                Vec::new()
            } else {
                complete.split('\n').map(str::to_owned).collect()
            };
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                rows,
            )
        })
        .collect();
    files.sort();
    files
}

fn is_cron(name: &str) -> bool {
    name.starts_with(CRON_KEY_PREFIX)
}

fn requests_containing(stub: &Stub, marker: &str) -> usize {
    stub.requests()
        .iter()
        .filter(|request| request.to_string().contains(marker))
        .count()
}

/// Real `cron.toml`, a profile selecting the real cron scheduler, and the flagged daemon.
async fn start_flagged_cron_daemon(env: &Env) -> DaemonProc {
    env.write_profile(
        "bgcron",
        &profile_toml("bgcron", "coding", None).replace(
            "[scheduler]\nadapter = \"none\"",
            "[scheduler]\nadapter = \"cron\"",
        ),
    );
    std::fs::write(
        env.config_dir.join("cron.toml"),
        format!(
            "[[jobs]]\nname = \"t238-bg\"\nschedule = \"* * * * * *\"\nprompt = \"{CRON_MARKER}\"\nforward = false\ntimeout_secs = 30\n"
        ),
    )
    .expect("write cron.toml");
    let mut daemon = DaemonProc {
        proc: env.spawn(
            &[
                "--record-local-traces",
                "--profile",
                "bgcron",
                "daemon",
                "start",
                "--foreground",
            ],
            false,
        ),
    };
    daemon.wait_ready(env, START).await;
    daemon
}

/// Wait for a scheduled turn's own request and its settled usage row.
async fn wait_for_cron_work(env: &Env, stub: &Stub) {
    poll_until(TURN, "the scheduled job's own provider request", || {
        (requests_containing(stub, CRON_MARKER) >= 1).then_some(())
    })
    .await;
    poll_until(FILES, "a usage row keyed by a scheduled session", || {
        read_jsonl_dir(&env.data_dir, "usage")
            .iter()
            .any(|(name, rows)| is_cron(name) && !rows.is_empty())
            .then_some(())
    })
    .await;
}

async fn stop(env: &Env, mut daemon: DaemonProc) {
    let stopped = env.daemon_stop().await;
    assert_eq!(stopped.code(), Some(0), "daemon stop: {stopped:?}");
    daemon.proc.wait_exit(EXIT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_job_on_a_flagged_daemon_does_work_but_creates_no_trace_store() {
    let stub = Stub::start().await;
    let env = Env::new(&stub);
    let daemon = start_flagged_cron_daemon(&env).await;

    wait_for_cron_work(&env, &stub).await;
    stop(&env, daemon).await;

    let usage = read_jsonl_dir(&env.data_dir, "usage");
    assert!(
        usage
            .iter()
            .any(|(name, rows)| is_cron(name) && !rows.is_empty()),
        "the scheduled job produced ordinary usage rows: {usage:?}"
    );
    assert!(
        usage.iter().all(|(name, _)| is_cron(name)),
        "only scheduled sessions ran: {usage:?}"
    );
    assert!(
        !env.data_dir.join("traces").exists(),
        "the real trace store was never created for scheduled work"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_attach_records_one_span_while_scheduled_turns_record_none() {
    let stub = Stub::start().await;
    let env = Env::new(&stub);
    let daemon = start_flagged_cron_daemon(&env).await;

    // The scheduler is genuinely running and doing provider work before the direct turn.
    wait_for_cron_work(&env, &stub).await;

    let mut attach = PlainAttach::spawn(&env);
    attach.send_line(DIRECT_MARKER);
    poll_until(TURN, "the direct turn's own provider request", || {
        (requests_containing(&stub, DIRECT_MARKER) >= 1).then_some(())
    })
    .await;
    // A usage row under a non-scheduled key settles the direct provider operation.
    poll_until(FILES, "the direct turn's usage row", || {
        read_jsonl_dir(&env.data_dir, "usage")
            .iter()
            .any(|(name, rows)| !is_cron(name) && !rows.is_empty())
            .then_some(())
    })
    .await;

    attach.close_stdin();
    let attach_exit = attach.proc.wait_exit(EXIT).await;
    assert!(attach_exit.success(), "{}", attach.proc.diagnostics());
    stop(&env, daemon).await;

    let usage = read_jsonl_dir(&env.data_dir, "usage");
    let direct: Vec<_> = usage.iter().filter(|(name, _)| !is_cron(name)).collect();
    assert_eq!(direct.len(), 1, "one direct session: {usage:?}");
    assert_eq!(direct[0].1.len(), 1, "one admitted direct call");
    assert!(
        usage
            .iter()
            .any(|(name, rows)| is_cron(name) && !rows.is_empty()),
        "scheduled turns did real provider work: {usage:?}"
    );

    let traces = read_jsonl_dir(&env.data_dir, "traces");
    assert_eq!(
        traces.len(),
        1,
        "one trace file, for the direct session: {traces:?}\n{}",
        store_report(&env.data_dir)
    );
    assert!(
        !is_cron(&traces[0].0),
        "no trace file is keyed by a scheduled session: {traces:?}"
    );
    assert_eq!(
        traces[0].0, direct[0].0,
        "the span is keyed by the direct ledger key"
    );
    assert_eq!(
        traces[0].1.len(),
        1,
        "exactly the direct turn's span, none for any cron turn"
    );
    let span: Value = serde_json::from_str(&traces[0].1[0]).expect("span row is JSON");
    assert_eq!(span["outcome"], Value::from("ok"));
    assert_eq!(
        span["name"],
        Value::from("rustain.provider.stream_completion")
    );
}
