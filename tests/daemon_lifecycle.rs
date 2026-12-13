//! Story 12.1a integration tests — the real `rustain daemon` lifecycle through
//! `assert_cmd` (drives the built binary, so `start`'s re-exec/`setsid` detach is
//! exercised end-to-end). Unix-only (the daemon is Unix-only in 12.1a).
//!
//! Isolation: each test uses its own temp workspace + `RUSTAIN_DATA_DIR` +
//! `RUSTAIN_CONFIG_DIR`, set per-spawned-process (never via the test process's
//! global env), so the tests are parallel-safe. The PID file is workspace-scoped
//! and the socket lives under the temp data dir, so daemons never collide.

#![cfg(unix)]

use std::path::Path;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use predicates::str::contains;

#[cfg(feature = "a2a")]
use wiremock::matchers::{method, path};
#[cfg(feature = "a2a")]
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Build a `rustain` invocation pinned to the given isolated dirs.
fn daemon_cmd(workspace: &Path, data: &Path, config: &Path) -> Command {
    let mut c = Command::cargo_bin("rustain").expect("cargo bin rustain");
    c.current_dir(workspace)
        .env("RUSTAIN_DATA_DIR", data)
        .env("RUSTAIN_CONFIG_DIR", {
            // An explicitly named config directory must exist and hold a config.toml.
            let __dir = config;
            std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
            if !__dir.join("config.toml").exists() {
                std::fs::write(__dir.join("config.toml"), "").unwrap();
            }
            __dir
        });
    c
}

struct Dirs {
    ws: tempfile::TempDir,
    data: tempfile::TempDir,
    cfg: tempfile::TempDir,
}

fn dirs() -> Dirs {
    Dirs {
        ws: tempfile::tempdir().unwrap(),
        data: tempfile::tempdir_in(env!("HOME")).unwrap(),
        cfg: tempfile::tempdir_in(env!("HOME")).unwrap(),
    }
}

impl Dirs {
    fn cmd(&self) -> Command {
        daemon_cmd(self.ws.path(), self.data.path(), self.cfg.path())
    }
    fn pid_path(&self) -> std::path::PathBuf {
        self.ws.path().join(".rustain").join("daemon.pid")
    }
}

#[cfg(not(feature = "a2a"))]
#[test]
fn configured_a2a_peer_refuses_daemon_start_with_the_existing_feature_message() {
    let d = dirs();
    let config_dir = d.ws.path().join(".rustain");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("a2a.json"),
        r#"{"agents":{"peer":{"url":"https://peer.example"}}}"#,
    )
    .unwrap();

    d.cmd()
        .args(["daemon", "start", "--foreground"])
        .assert()
        .failure()
        .stderr(contains(
            "A2A peers or serving are configured, but this build has the `a2a` feature disabled",
        ));
}

/// Story C-12 (review L1): a profile that selects Slack, started through the
/// real `rustain --profile … daemon start` front door with `SLACK_APP_TOKEN`
/// unset, fails before readiness with the clear missing-token message — no
/// PID file, no socket, no network (composition stops before any connect). The
/// supervised `--foreground` body prints it on stderr; the detached start
/// reports the child's exit and the child's log carries it.
#[cfg(feature = "slack")]
#[test]
fn slack_profile_without_its_app_token_refuses_daemon_start_clearly() {
    const SENTINEL: &str = "C12-INERT-SENTINEL-NOT-A-TOKEN";
    let d = dirs();
    let profiles = d.cfg.path().join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join("chat.toml"),
        "name = \"chat\"\nextends = \"base\"\n[channels]\nadapter = \"slack\"\n\
         [channels.config]\nallowed_user_ids = [\"U012ABCDEF\"]\n",
    )
    .unwrap();
    let start = |args: &[&str]| {
        let mut cmd = d.cmd();
        cmd.env_remove("SLACK_APP_TOKEN")
            .env("SLACK_BOT_TOKEN", SENTINEL)
            .args(["--profile", "chat", "daemon", "start"])
            .args(args)
            .timeout(Duration::from_secs(60))
            .output()
            .unwrap()
    };

    let foreground = start(&["--foreground"]);
    let stderr = String::from_utf8_lossy(&foreground.stderr);
    assert!(!foreground.status.success(), "{foreground:?}");
    assert!(
        stderr.contains("SLACK_APP_TOKEN env var required for slack adapter"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(SENTINEL),
        "the bot token never reaches output"
    );
    assert!(!d.pid_path().exists(), "a refused start writes no PID file");

    let detached = start(&[]);
    let stderr = String::from_utf8_lossy(&detached.stderr);
    assert!(!detached.status.success(), "{detached:?}");
    assert!(
        stderr.contains("daemon child exited before becoming ready"),
        "{stderr}"
    );
    let log = std::fs::read_to_string(d.ws.path().join(".rustain").join("daemon.log"))
        .expect("the detached child's log");
    assert!(
        log.contains("SLACK_APP_TOKEN env var required for slack adapter"),
        "{log}"
    );
    assert!(
        !log.contains(SENTINEL),
        "the bot token never reaches the log"
    );
    assert!(!d.pid_path().exists(), "a refused start writes no PID file");
}

/// `--profile` reaches what the daemon commands re-invoke: the detached child
/// `daemon start` spawns and the unit `daemon install` writes both carry the
/// profile this invocation resolved, not the config file's default (`coding`).
#[test]
fn cli_profile_reaches_the_detached_child_and_the_service_unit() {
    let d = dirs();
    let profiles = d.cfg.path().join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join("chat.toml"),
        "name = \"chat\"\nextends = \"base\"\n",
    )
    .unwrap();

    #[cfg(target_os = "linux")]
    d.cmd()
        .args(["--profile", "chat", "daemon", "install", "--print"])
        .assert()
        .success()
        .stdout(contains(" --profile chat daemon start --foreground"));
    #[cfg(target_os = "macos")]
    d.cmd()
        .args(["--profile", "chat", "daemon", "install", "--print"])
        .assert()
        .success()
        .stdout(contains("<string>--profile</string>\n"))
        .stdout(contains("<string>chat</string>"));

    d.cmd()
        .args(["--profile", "chat", "daemon", "start"])
        .assert()
        .success()
        .stdout(contains("Daemon started"));
    let pid_file = std::fs::read_to_string(d.pid_path()).expect("pid file");
    d.cmd()
        .args(["daemon", "stop"])
        .assert()
        .success()
        .stdout(contains("Daemon stopped"));
    assert!(
        pid_file.contains("profile = \"chat\""),
        "the detached child runs the requested profile:\n{pid_file}"
    );
}

#[cfg(feature = "a2a")]
#[tokio::test]
async fn daemon_composition_starts_a2a_agent_card_discovery_for_configured_peers() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/agent-card.json"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"name":"Daemon Peer","skills":[{"id":"inspect","name":"Inspect"}]}"#,
            "application/json",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let d = dirs();
    let workspace_config = d.ws.path().join(".rustain");
    std::fs::create_dir_all(&workspace_config).unwrap();
    std::fs::write(
        workspace_config.join("a2a.json"),
        format!(
            r#"{{"agents":{{"daemon-peer":{{"url":"{}"}}}}}}"#,
            server.uri()
        ),
    )
    .unwrap();

    let log_dir = d.data.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("rustain"))
        .current_dir(d.ws.path())
        .env("RUSTAIN_DATA_DIR", d.data.path())
        .env("RUSTAIN_CONFIG_DIR", {
            // An explicitly named config directory must exist and hold a config.toml.
            let __dir = d.cfg.path();
            std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
            if !__dir.join("config.toml").exists() {
                std::fs::write(__dir.join("config.toml"), "").unwrap();
            }
            __dir
        })
        .env("RUSTAIN_LOG_PATH", log_dir.join("rustain.log"))
        .args(["daemon", "start", "--foreground"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(crate::common::process::ChildGuard::new)
        .unwrap();
    // 18.9b-a review patch — poll (bounded) for the daemon's card GET instead
    // of a fixed 250 ms sleep: wiremock verifies `.expect(1)` at server drop,
    // so killing the child before the fetch completed on a slow runner made
    // the test fail spuriously.
    let deadline = Instant::now() + Duration::from_secs(15);
    while server
        .received_requests()
        .await
        .map(|requests| requests.is_empty())
        .unwrap_or(true)
    {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the configured-peer daemon must remain running through boot discovery"
        );
        assert!(
            Instant::now() < deadline,
            "daemon never fetched the configured peer's AgentCard"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "the configured-peer daemon must remain running through boot discovery"
    );
    child.kill().unwrap();
    child.wait().unwrap();
    // 18.9b-a D1 — the happy path (composite profile) must stay SILENT: the
    // upgrade disclosure is a defect signal, not ambient noise.
    assert_eq!(
        read_log_mentions(&log_dir, "daemon toolset upgraded to host A2A peers"),
        0,
        "coding/composite profile with peers must not emit the upgrade disclosure"
    );
}

/// Story 19.18c `K15` (`P6`, `PQ1`) — the daemon root loads the item
/// capability key through the one loader helper, from `RUSTAIN_DATA_DIR`.
/// (i) A fresh data dir gains `item-capability.key`: 32 bytes, mode 0600.
/// (ii) A planted 31-byte key, then a 0644 key: the daemon still boots
/// through card discovery, logs the warning EXACTLY once, and never touches
/// the file. `M22` → RED: propagate the load error (the daemon exits).
/// `M36` → RED: regenerate the file when the load fails (its bytes change).
#[cfg(feature = "a2a")]
#[tokio::test]
async fn daemon_root_loads_the_item_capability_key_and_never_rewrites_a_bad_one() {
    use std::os::unix::fs::PermissionsExt;

    const WARNING: &str = "A2A item capability key unusable";
    let boot = |planted: Option<(Vec<u8>, u32)>| async move {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/agent-card.json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"name":"Key Peer","skills":[{"id":"inspect","name":"Inspect"}]}"#,
                "application/json",
            ))
            .mount(&server)
            .await;
        let d = dirs();
        let workspace_config = d.ws.path().join(".rustain");
        std::fs::create_dir_all(&workspace_config).unwrap();
        std::fs::write(
            workspace_config.join("a2a.json"),
            format!(
                r#"{{"agents":{{"key-peer":{{"url":"{}"}}}}}}"#,
                server.uri()
            ),
        )
        .unwrap();
        let key_path = d.data.path().join("item-capability.key");
        if let Some((bytes, mode)) = &planted {
            std::fs::write(&key_path, bytes).unwrap();
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(*mode)).unwrap();
        }
        let before = planted.as_ref().map(|_| {
            (
                std::fs::read(&key_path).unwrap(),
                std::fs::metadata(&key_path).unwrap().modified().unwrap(),
            )
        });
        let log_dir = d.data.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("rustain"))
            .current_dir(d.ws.path())
            .env("RUSTAIN_DATA_DIR", d.data.path())
            .env("RUSTAIN_CONFIG_DIR", {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = d.cfg.path();
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            })
            .env("RUSTAIN_LOG_PATH", log_dir.join("rustain.log"))
            .args(["daemon", "start", "--foreground"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(crate::common::process::ChildGuard::new)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while server
            .received_requests()
            .await
            .map(|requests| requests.is_empty())
            .unwrap_or(true)
            || (planted.is_some() && read_log_mentions(&log_dir, WARNING) == 0)
        {
            assert!(
                child.try_wait().unwrap().is_none(),
                "the daemon boots whatever the key's state"
            );
            assert!(
                Instant::now() < deadline,
                "the daemon never reached discovery"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(child.try_wait().unwrap().is_none(), "still running");
        child.kill().unwrap();
        child.wait().unwrap();
        let after = std::fs::read(&key_path).ok().map(|bytes| {
            (
                bytes,
                std::fs::metadata(&key_path).unwrap().modified().unwrap(),
            )
        });
        (
            read_log_mentions(&log_dir, WARNING),
            before,
            after,
            std::fs::metadata(&key_path).ok(),
        )
    };

    // (i) generated on first use, in the data dir the root resolved.
    let (warnings, _, after, metadata) = boot(None).await;
    assert_eq!(warnings, 0, "a missing file is generated, not a failure");
    let (bytes, _) = after.expect("the root generated item-capability.key");
    assert_eq!(bytes.len(), 32);
    assert_eq!(metadata.unwrap().permissions().mode() & 0o777, 0o600);

    // (ii) an existing but unusable file: boot, warn once, never touch it.
    for planted in [(vec![7u8; 31], 0o600), (vec![7u8; 32], 0o644)] {
        let (warnings, before, after, _) = boot(Some(planted)).await;
        assert_eq!(warnings, 1, "one warning naming the path and cause");
        assert_eq!(
            after, before,
            "the key file's bytes and mtime are unchanged"
        );
    }
}

/// 18.9b-a D1 (party-mode ruling 2026-09-06, owner-approved Shape A): `base`
/// resolves builtin-only tools, which cannot host the a2a provider install —
/// before the upgrade such a daemon booted and even fetched the peer's
/// AgentCard (egress composition is profile-independent) while the provider
/// silently never installed. The daemon must BOOT WORKING: the toolset
/// upgrades to the composite and the widening is disclosed in the log.
#[cfg(feature = "a2a")]
#[tokio::test]
async fn base_profile_daemon_with_peers_upgrades_toolset_and_discloses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/agent-card.json"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"name":"Base Peer","skills":[{"id":"inspect","name":"Inspect"}]}"#,
            "application/json",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let d = dirs();
    let workspace_config = d.ws.path().join(".rustain");
    std::fs::create_dir_all(&workspace_config).unwrap();
    std::fs::write(
        workspace_config.join("a2a.json"),
        format!(
            r#"{{"agents":{{"base-peer":{{"url":"{}"}}}}}}"#,
            server.uri()
        ),
    )
    .unwrap();

    let log_dir = d.data.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("rustain"))
        .current_dir(d.ws.path())
        .env("RUSTAIN_DATA_DIR", d.data.path())
        .env("RUSTAIN_CONFIG_DIR", {
            // An explicitly named config directory must exist and hold a config.toml.
            let __dir = d.cfg.path();
            std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
            if !__dir.join("config.toml").exists() {
                std::fs::write(__dir.join("config.toml"), "").unwrap();
            }
            __dir
        })
        .env("RUSTAIN_LOG_PATH", log_dir.join("rustain.log"))
        .args(["daemon", "start", "--foreground", "--profile", "base"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(crate::common::process::ChildGuard::new)
        .unwrap();

    // Boot discovery still fires: egress composition happens before the
    // toolset install, on every profile (this is what made D1 silent).
    let deadline = Instant::now() + Duration::from_secs(15);
    while server
        .received_requests()
        .await
        .map(|requests| requests.is_empty())
        .unwrap_or(true)
    {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the base-profile peer daemon must boot, not refuse"
        );
        assert!(
            Instant::now() < deadline,
            "daemon never fetched the configured peer's AgentCard"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "the base-profile peer daemon must boot, not refuse"
    );

    // The disclosure must land in the daemon log exactly once (bounded poll:
    // the warn fires during build_daemon_core, concurrent with discovery).
    let needle = "daemon toolset upgraded to host A2A peers";
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut mentions;
    loop {
        mentions = read_log_mentions(&log_dir, needle);
        if mentions > 0 || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        mentions, 1,
        "exactly one upgrade disclosure expected in {:?}",
        log_dir
    );

    child.kill().unwrap();
    child.wait().unwrap();
}

/// Count needle mentions across the daemon's daily-rotated log files in
/// `log_dir` (tracing_appender names them `<prefix>.<date>`).
#[cfg(feature = "a2a")]
fn read_log_mentions(log_dir: &Path, needle: &str) -> usize {
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir(log_dir) {
        for entry in entries.flatten() {
            if let Ok(body) = std::fs::read_to_string(entry.path()) {
                count += body.lines().filter(|l| l.contains(needle)).count();
            }
        }
    }
    count
}
#[test]
fn start_status_stop_full_lifecycle() {
    let d = dirs();

    // start → ready within budget, prints PID, writes PID file (AC-1).
    d.cmd()
        .args(["daemon", "start"])
        .assert()
        .success()
        .stdout(contains("Daemon started"));
    assert!(d.pid_path().exists(), "start must write the PID file");

    // The daemon persists its initial conversation before opening its socket.
    d.cmd()
        .args(["daemon", "status"])
        .assert()
        .success()
        .stdout(contains("Daemon running"))
        .stdout(contains("PID:"))
        .stdout(contains("Active conversations: 1"))
        .stdout(contains("Resident memory:"));

    // status --json → scriptable, running=true.
    d.cmd()
        .args(["daemon", "status", "--json"])
        .assert()
        .success()
        .stdout(contains("\"running\": true"))
        .stdout(contains("\"active_conversations\": 1"));

    // stop → graceful, removes PID file + socket (AC-3).
    d.cmd()
        .args(["daemon", "stop"])
        .assert()
        .success()
        .stdout(contains("Daemon stopped"));
    assert!(!d.pid_path().exists(), "stop must remove the PID file");

    // status after stop → clear "not running" line + non-zero exit (AC-2).
    d.cmd()
        .args(["daemon", "status"])
        .assert()
        .failure()
        .stdout(contains("Daemon not running"));
}

#[test]
fn second_start_reports_one_refusal_without_stopping_the_running_daemon() {
    let d = dirs();
    d.cmd().args(["daemon", "start"]).assert().success();
    let original_pid_file = std::fs::read_to_string(d.pid_path()).expect("pid file");

    let second = d.cmd().args(["daemon", "start"]).assert().failure();
    let stderr = String::from_utf8_lossy(&second.get_output().stderr);
    assert_eq!(
        stderr.matches("already running").count(),
        1,
        "expected one refusal, not a second generic restatement: {stderr}"
    );
    assert!(
        stderr.contains("rustain daemon stop"),
        "the refusal must retain actionable stop guidance: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(d.pid_path()).expect("original daemon still owns its PID file"),
        original_pid_file
    );
    d.cmd().args(["daemon", "status"]).assert().success();
    d.cmd().args(["daemon", "stop"]).assert().success();
}

#[test]
fn stale_pid_file_is_reclaimed_automatically() {
    let d = dirs();
    // Hand-write a PID file pointing at an almost-certainly-dead PID (AC-9 stale path).
    std::fs::create_dir_all(d.ws.path().join(".rustain")).unwrap();
    let stale = format!(
        "pid = 2147483632\n\
         socket_path = \"/tmp/rustain-stale.sock\"\n\
         workspace = \"{}\"\n\
         started_at_unix = 1700000000\n\
         profile = \"coding\"\n",
        d.ws.path().display()
    );
    std::fs::write(d.pid_path(), stale).unwrap();

    // start must reclaim it and proceed (no manual cleanup required).
    d.cmd()
        .args(["daemon", "start"])
        .assert()
        .success()
        .stdout(contains("Daemon started"));

    d.cmd().args(["daemon", "stop"]).assert().success();
}

#[test]
fn stop_when_not_running_is_idempotent() {
    let d = dirs();
    d.cmd()
        .args(["daemon", "stop"])
        .assert()
        .success()
        .stdout(contains("Daemon not running"));
}

#[test]
fn nfr47_startup_and_nfr48_shutdown_within_budget() {
    let d = dirs();

    let t0 = Instant::now();
    d.cmd().args(["daemon", "start"]).assert().success();
    let startup = t0.elapsed();
    assert!(
        startup < Duration::from_secs(3),
        "NFR47: startup→ready must be < 3s, took {startup:?}"
    );

    let t1 = Instant::now();
    d.cmd().args(["daemon", "stop"]).assert().success();
    let shutdown = t1.elapsed();
    assert!(
        shutdown < Duration::from_secs(5),
        "NFR48: graceful shutdown must be < 5s, took {shutdown:?}"
    );
}

/// NFR46 — idle RSS < 30MB. The **slow truth gate** of Story 12.2b's two-speed
/// laziness check (AC1b): the in-process FAST gate
/// (`daemon::runtime::tests::runtime_is_lazy_and_built_exactly_once` — build-counter
/// 0/1/1, `OnceCell` unset-then-set) proves the daemon does not eagerly build its
/// turn runtime; THIS gate proves the RSS consequence — an idle daemon that has
/// NEVER been attached/messaged holds no live provider connection and stays under
/// 30MB.
///
/// `#[ignore]`d by default per the AC-12-1a-4 exemption: idle RSS depends on which
/// cargo features are compiled in (default pulls anthropic/openai/ollama/mcp/
/// meta-search) and on the build profile; a debug+all-features build is a known
/// ~39MB outlier. **Evidence = a dated recorded GREEN from the EXISTING 12.1a/12.1d
/// systemd nightly lane on a release build** (per AC1b; never the mere existence of
/// this `#[ignore]`d test — the 12.1b scar). Run with `--ignored` on `--release`.
///
/// Anti-theater (AC1b): the daemon is sampled while genuinely IDLE — the test never
/// attaches or sends a `UserMessage`, so the lazy `OnceCell` is never initialised;
/// and RSS is the PEAK over a sampling window, not a single lucky read.
#[test]
#[ignore = "NFR46 idle RSS<30MB (AC1b slow gate) — feature/profile dependent; release-only on the systemd nightly lane (AC-12-1a-4 exemption)"]
#[cfg(target_os = "linux")]
fn nfr46_idle_rss_under_30mb() {
    let d = dirs();
    d.cmd().args(["daemon", "start"]).assert().success();

    let pid: u32 = std::fs::read_to_string(d.pid_path())
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("pid = "))
        .and_then(|n| n.trim().parse().ok())
        .unwrap();

    let read_rss = || -> u64 {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|r| r.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .expect("VmRSS readable")
    };

    // Sample the PEAK over a window (10×@200ms) — a single read could miss a
    // transient allocation spike (AC1b "assert max — not a single read").
    let mut peak_kb = 0u64;
    for _ in 0..10 {
        peak_kb = peak_kb.max(read_rss());
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    d.cmd().args(["daemon", "stop"]).assert().success();

    assert!(
        peak_kb < 30 * 1024,
        "NFR46/AC1b: idle (never-activated) daemon peak RSS must be < 30MB, was {:.1}MB",
        peak_kb as f64 / 1024.0
    );
}
