#![cfg(unix)]
//! Story 23.8 — local provider-span recording by consent, and the separate
//! `rustain export` of one session's usage and spans (D-50/D-51, AC1–AC6, W1–W4).
//!
//! Every witness drives the **real `rustain` binary** as a subprocess with a
//! cleared environment and private per-test directories. The provider is an
//! isolated loopback Ollama double (one scripted `/api/chat`, no tools, terminal
//! `done:true`, `prompt_eval_count:7`, `eval_count:2`); spans are only ever the
//! ones a real flagged `ask` recorded — no test writes a provider span. Negative
//! trace fixtures are byte-edits of the span a real run produced.
//!
//! * Always on: argument refusal before any effect, native file export of seeded
//!   *usage* rows (types, absence vs zero, provenance, refusals, caps), digest of
//!   the reference receipts.
//! * `ollama`: consent (flag on/off), file export of the real span + ledger row,
//!   trace-side refusals.
//! * `otlp-http` + `mcp` (the `mcp` feature carries `rustls`): a scripted HTTPS
//!   collector with a disposable per-process CA (`SSL_CERT_FILE` only), checked
//!   structurally against the reference receipts in `fixtures/23_8_otlp/`.
//!   Scripted replies prove client behaviour only; the real Collector proof is a
//!   separate run (see the manifest).
//! * No `otlp-http`: `--otlp-endpoint` fails with the fixed message, no transport.
//!
//! Not covered here (other surfaces): TUI / ACP / daemon consent routes, `cancelled` and
//! `aborted` (process death by signal runs no destructor, so the admitted-future `Drop`
//! path is a turn-runtime unit witness only), accounting-retry sums and the ledger-barrier
//! ordering (turn runtime unit tests), contended-append locking, trace row/size cap
//! acceptance at the cap. The Ollama adapter synthesizes a terminal at EOF, so
//! `incomplete` is only reachable here through the openai-compatible route.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

#[path = "common/data_root_parent.rs"]
pub(crate) mod data_root_parent;
#[path = "common/store_report.rs"]
mod store_report;

const ARGV_SENTINEL: &str = "S23_8_ARGV_SENTINEL";
const LEDGER_SESSION: &str = "sess-b0b";
const IGNORED_SENTINELS: [&str; 5] = [
    "S23_8_CONV",
    "S23_8_PROVIDER",
    "S23_8_MODEL",
    "424242",
    LEDGER_SESSION,
];
const PARSER_PHRASES: [&str; 5] = [
    "serde",
    "expected value",
    "at line",
    "EOF while",
    "invalid type",
];
const NO_RECORDS: &str = "no records for selected session";

const USAGE_OK: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/23_8_otlp/usage-ok.json"
);
const TRACE_OK: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/23_8_otlp/trace-ok.json"
);

// ───────────────────────── harness ─────────────────────────

/// Owner-private unique directory for the data dir, output parent and every path that
/// must share their filesystem. With `RUSTAIN_TRACE_TEST_HOME` set, the directory is
/// created inside the canonical form of that path, which must be an absolute, existing,
/// non-group/world-writable directory owned by the effective user; any violation fails
/// the test before anything is created and never falls back. Without it, the directory
/// is created under `data_root_parent::data_root_parent()` (`HOME`, else `/var/tmp`). The variable is never passed to the
/// product child.
fn private_tempdir() -> tempfile::TempDir {
    use std::os::unix::fs::MetadataExt;
    let Some(value) = std::env::var_os("RUSTAIN_TRACE_TEST_HOME") else {
        return tempfile::tempdir_in(data_root_parent::data_root_parent()).unwrap();
    };
    let parent = PathBuf::from(value);
    assert!(
        parent.is_absolute(),
        "RUSTAIN_TRACE_TEST_HOME must be an absolute path, got {parent:?}"
    );
    let parent = fs::canonicalize(&parent)
        .unwrap_or_else(|e| panic!("RUSTAIN_TRACE_TEST_HOME {parent:?} is not accessible: {e}"));
    let meta = fs::metadata(&parent)
        .unwrap_or_else(|e| panic!("RUSTAIN_TRACE_TEST_HOME {parent:?} is not accessible: {e}"));
    assert!(
        meta.is_dir(),
        "RUSTAIN_TRACE_TEST_HOME {parent:?} must be a directory"
    );
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    assert_eq!(
        meta.uid(),
        euid,
        "RUSTAIN_TRACE_TEST_HOME {parent:?} must be owned by the effective user"
    );
    assert_eq!(
        meta.mode() & 0o022,
        0,
        "RUSTAIN_TRACE_TEST_HOME {parent:?} must not be group- or world-writable"
    );
    tempfile::tempdir_in(&parent).unwrap_or_else(|e| {
        panic!("cannot create a private tempdir in RUSTAIN_TRACE_TEST_HOME {parent:?}: {e}")
    })
}

struct Fx {
    root: tempfile::TempDir,
    data: PathBuf,
    /// Owner-private unique directory holding the data dir, the output parent and every
    /// path that must share its filesystem (hard links): under HOME by default, or under
    /// `RUSTAIN_TRACE_TEST_HOME` (e.g. a dedicated per-job data volume) when set. Never
    /// the Cargo target dir (group-writable ancestry) or host TMP.
    private: tempfile::TempDir,
}

impl Fx {
    /// `data` does not exist yet: every refusal can prove it was never created.
    fn bare() -> Self {
        let private = private_tempdir();
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        Self::with_private(root, private)
    }

    fn with_private(root: tempfile::TempDir, private: tempfile::TempDir) -> Self {
        let base = fs::canonicalize(private.path()).unwrap();
        fs::create_dir(base.join("out")).unwrap();
        fs::set_permissions(base.join("out"), fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            data: base.join("data"),
            private,
        }
    }

    fn cmd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustain"));
        command
            .env_clear()
            .env("HOME", self.root.path().join("home"))
            .env("RUSTAIN_CONFIG_DIR", {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = self.root.path().join("config");
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            })
            .env("RUSTAIN_DATA_DIR", &self.data)
            .env("TZ", "UTC")
            .current_dir(self.root.path().join("workspace"));
        command
    }

    fn out(&self, name: &str) -> PathBuf {
        self.private.path().join("out").join(name)
    }

    fn export_file(&self, session: &str, target: &Path) -> Command {
        let mut command = self.cmd();
        command
            .args(["export", "--session-id", session, "--file"])
            .arg(target);
        command
    }

    fn usage_path(&self, session: &str) -> PathBuf {
        self.data.join("usage").join(format!("{session}.jsonl"))
    }

    fn trace_path(&self, session: &str) -> PathBuf {
        self.data.join("traces").join(format!("{session}.jsonl"))
    }

    /// Stock owner-controlled layout: data 0700, usage 0755, file 0644.
    fn seed_usage(&self, session: &str, lines: &[String]) -> PathBuf {
        fs::create_dir_all(self.data.join("usage")).unwrap();
        fs::set_permissions(&self.data, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(self.data.join("usage"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = self.usage_path(session);
        let mut text = lines.join("\n");
        text.push('\n');
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        path
    }

    fn data_snapshot(&self) -> BTreeMap<String, (u32, Vec<u8>)> {
        snapshot(&self.data)
    }

    fn out_is_empty(&self) -> bool {
        fs::read_dir(self.private.path().join("out"))
            .unwrap()
            .count()
            == 0
    }
}

async fn run(mut cmd: Command) -> Output {
    cmd.stdin(Stdio::null());
    tokio::time::timeout(
        Duration::from_secs(60),
        tokio::task::spawn_blocking(move || cmd.output()),
    )
    .await
    .expect("CLI did not exit")
    .expect("join CLI")
    .expect("launch CLI")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// [`assert_exit`] whose failure message also carries the trusted store's report.
fn assert_exit_in(output: &Output, code: i32, fx: &Fx) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        store_report::store_report(&fx.data)
    );
}

/// Unwraps a read of the trusted store; a failure carries the store's report.
fn or_report<T>(fx: &Fx, result: std::io::Result<T>) -> T {
    result.unwrap_or_else(|e| panic!("{e}\n{}", store_report::store_report(&fx.data)))
}

/// Exit `code`, and neither stream carries an ignored sentinel, an argv
/// sentinel, or a parser's own words.
fn assert_refused(output: &Output, code: i32, sentinels: &[&str]) {
    assert_exit(output, code);
    let all = text(output);
    for needle in sentinels
        .iter()
        .chain(IGNORED_SENTINELS.iter())
        .chain([ARGV_SENTINEL].iter())
        .chain(PARSER_PHRASES.iter())
    {
        assert!(!all.contains(needle), "{needle:?} leaked in: {all}");
    }
}

fn snapshot(dir: &Path) -> BTreeMap<String, (u32, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, (u32, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(base).unwrap().display().to_string();
            let mode = meta.permissions().mode();
            if meta.is_dir() {
                out.insert(format!("{rel}/"), (mode, Vec::new()));
                walk(base, &path, out);
            } else if meta.is_file() {
                out.insert(rel, (mode, fs::read(&path).unwrap()));
            } else {
                out.insert(rel, (mode, Vec::new()));
            }
        }
    }
    let mut out = BTreeMap::new();
    if dir.exists() {
        walk(dir, dir, &mut out);
    }
    out
}

fn usage_row(
    session: &str,
    ts: i64,
    provenance: Option<&str>,
    tin: u32,
    tout: u32,
    extra: &[(&str, u32)],
) -> Value {
    let mut usage = json!({"tokensIn": tin, "tokensOut": tout, "parentCtx": 424242});
    for (key, value) in extra {
        usage[*key] = json!(value);
    }
    let mut row = json!({
        "timestampMs": ts, "sessionId": session, "conversationId": "S23_8_CONV",
        "providerId": "S23_8_PROVIDER", "model": "S23_8_MODEL", "tier": "flagship",
        "stepKind": "edit", "escalationReason": "none", "usage": usage,
    });
    if let Some(provenance) = provenance {
        row["provenance"] = json!(provenance);
    }
    row
}

fn lines(rows: &[Value]) -> Vec<String> {
    rows.iter().map(Value::to_string).collect()
}

fn expect_usage(row: &Value, provenance: &str) -> Value {
    let usage = &row["usage"];
    let mut out = json!({
        "timestampMs": row["timestampMs"], "provenance": provenance,
        "tokensIn": usage["tokensIn"], "tokensOut": usage["tokensOut"],
    });
    for key in ["cacheReadTokens", "cacheCreationTokens", "reasoningTokens"] {
        if !usage[key].is_null() {
            out[key] = usage[key].clone();
        }
    }
    out
}

fn assert_file_published(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap();
    let body = std::str::from_utf8(&bytes).expect("UTF-8 export");
    assert!(body.ends_with('\n') && !body.ends_with("\n\n"), "{body:?}");
    let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "published file mode");
    serde_json::from_str(body.trim_end_matches('\n')).unwrap()
}

fn idle_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn assert_idle(listener: &TcpListener) {
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("idle listener was contacted: {other:?}"),
    }
}

fn point_proxies_at(command: &mut Command, port: u16) {
    let url = format!("http://127.0.0.1:{port}");
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        command.env(key, &url);
    }
    command
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &url)
        .env("OTEL_EXPORTER_OTLP_HEADERS", "authorization=S23_8_HDR");
}

// ───────────────────────── reference receipts ─────────────────────────

#[test]
fn reference_receipts_match_the_manifest_digests() {
    for (path, digest) in [
        (
            USAGE_OK,
            "9aba0a2ef287a61c24120f1be554948e91dc1517cf8fb94c8cf7a58d5867d253",
        ),
        (
            TRACE_OK,
            "cf0c90dae01184970297daac1c4b1ab7496d2514d3619e739e79fedbe313e38b",
        ),
    ] {
        let bytes = fs::read(path).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&bytes)), digest, "{path}");
        let receipt: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(receipt["response"], json!({"partialSuccess": {}}));
    }
    let manifest = fs::read_to_string(Path::new(USAGE_OK).with_file_name("manifest.md")).unwrap();
    for needle in [
        "9aba0a2ef287a61c24120f1be554948e91dc1517cf8fb94c8cf7a58d5867d253",
        "cf0c90dae01184970297daac1c4b1ab7496d2514d3619e739e79fedbe313e38b",
        "542120312dd55a68239aef9e28a8516ff5024e92c9b58679511c0adcf4511694",
        "0.120.1",
    ] {
        assert!(manifest.contains(needle), "{needle}");
    }
}

// ───────────────────────── AC1 / AC4: argument refusal ─────────────────────────

#[tokio::test]
async fn bad_export_and_record_arguments_exit_2_before_any_effect() {
    let fx = Fx::bare();
    let target = fx.out("never.json");
    let target = target.to_str().unwrap();
    let url = format!("https://{ARGV_SENTINEL}.invalid/x");
    let cases: Vec<Vec<String>> = vec![
        vec!["export".into()],
        vec!["export".into(), "--session-id".into(), "abc".into()],
        vec![
            "export".into(),
            "--session-id".into(),
            "abc".into(),
            "--file".into(),
            target.into(),
            "--otlp-endpoint".into(),
            "https://127.0.0.1:9".into(),
        ],
        vec!["export".into(), "--all".into()],
        vec![
            "export".into(),
            "--session-id".into(),
            "abc".into(),
            format!("--{ARGV_SENTINEL}"),
        ],
        vec!["export".into(), url.clone()],
        vec![
            "export".into(),
            "--session-id".into(),
            "abc".into(),
            "--file".into(),
            target.into(),
            url.clone(),
        ],
        vec![
            "--record-local-traces".into(),
            "export".into(),
            "--session-id".into(),
            "abc".into(),
            "--file".into(),
            target.into(),
        ],
        vec![
            "--serve-a2a=127.0.0.1:9".into(),
            "export".into(),
            "--session-id".into(),
            "abc".into(),
            "--file".into(),
            target.into(),
        ],
        vec![
            "--record-local-traces".into(),
            "ask".into(),
            "--dry-run".into(),
            ARGV_SENTINEL.into(),
        ],
        vec![
            "--record-local-traces".into(),
            "daemon".into(),
            "attach".into(),
        ],
        vec![
            "ask".into(),
            "--record-local-traces".into(),
            ARGV_SENTINEL.into(),
        ],
        vec![
            "--record-local-traces=1".into(),
            "ask".into(),
            ARGV_SENTINEL.into(),
        ],
    ];
    for args in cases {
        let mut cmd = fx.cmd();
        cmd.args(&args);
        let output = run(cmd).await;
        assert_refused(&output, 2, &[]);
        assert!(
            text(&output).to_lowercase().contains("usage"),
            "fixed usage for {args:?}: {}",
            text(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    assert!(!fx.data.exists(), "refusal created the data dir");
    assert!(fx.out_is_empty());
    // Only the config.toml a named config directory must hold; nothing else was written.
    assert_eq!(
        fs::read_dir(fx.root.path().join("config"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>(),
        ["config.toml"]
    );
}

#[tokio::test]
async fn help_and_version_still_work_and_name_the_export_surface() {
    let fx = Fx::bare();
    for args in [vec!["--help"], vec!["--version"], vec!["export", "--help"]] {
        let mut cmd = fx.cmd();
        cmd.args(&args);
        let output = run(cmd).await;
        assert_exit(&output, 0);
        assert!(!output.stdout.is_empty(), "{args:?}");
    }
    let mut cmd = fx.cmd();
    cmd.arg("--help");
    let help = text(&run(cmd).await);
    assert!(help.contains("--record-local-traces"), "{help}");
    assert!(help.contains("export"), "{help}");
    assert!(!fx.data.exists());
}

// ───────────────────────── AC4 / AC5 / W3: native file export of usage ─────────────────────────

#[tokio::test]
async fn export_accepts_a_generated_session_id_starting_with_a_hyphen() {
    const SESSION: &str = "-hf48_demo9jb98g2f3ka";
    let fx = Fx::bare();
    let row = usage_row(SESSION, 1_700_000_000_001, Some("observed"), 7, 2, &[]);
    fx.seed_usage(SESSION, &lines(std::slice::from_ref(&row)));
    let target = fx.out("leading-hyphen.json");
    let output = run(fx.export_file(SESSION, &target)).await;
    assert_exit(&output, 0);
    assert_eq!(
        assert_file_published(&target),
        json!({"v": 1, "usage": [expect_usage(&row, "observed")], "spans": []})
    );
}

#[tokio::test]
async fn file_export_projects_usage_exactly_and_leaves_inputs_alone() {
    let fx = Fx::bare();
    let rows = [
        usage_row(
            LEDGER_SESSION,
            1_700_000_000_001,
            Some("observed"),
            7,
            2,
            &[
                ("cacheReadTokens", 3),
                ("cacheCreationTokens", 0),
                ("reasoningTokens", 1),
            ],
        ),
        usage_row(
            LEDGER_SESSION,
            1_700_000_000_002,
            Some("unknown"),
            0,
            0,
            &[],
        ),
        usage_row(LEDGER_SESSION, 1_700_000_000_003, None, 0, 0, &[]),
    ];
    fx.seed_usage(LEDGER_SESSION, &lines(&rows));
    fx.seed_usage(
        "other-session",
        &lines(&[usage_row(
            "other-session",
            1_700_000_000_009,
            Some("observed"),
            99_999,
            88_888,
            &[],
        )]),
    );
    let (proxy, port) = idle_listener();
    let before = fx.data_snapshot();
    let target = fx.out("bundle.json");
    let mut cmd = fx.export_file(LEDGER_SESSION, &target);
    point_proxies_at(&mut cmd, port);
    let output = run(cmd).await;
    assert_refused(&output, 0, &["99999", "88888"]);
    assert!(output.stderr.is_empty(), "{}", text(&output));
    assert_idle(&proxy);
    assert_eq!(
        before,
        fx.data_snapshot(),
        "inputs changed or directories appeared"
    );
    assert!(!fx.data.join("traces").exists());

    let bundle = assert_file_published(&target);
    assert_eq!(
        bundle,
        json!({
            "v": 1,
            "usage": [
                {"timestampMs": 1_700_000_000_001i64, "provenance": "observed",
                 "tokensIn": 7, "tokensOut": 2, "cacheReadTokens": 3,
                 "cacheCreationTokens": 0, "reasoningTokens": 1},
                {"timestampMs": 1_700_000_000_002i64, "provenance": "unknown",
                 "tokensIn": 0, "tokensOut": 0},
                {"timestampMs": 1_700_000_000_003i64, "provenance": "legacy",
                 "tokensIn": 0, "tokensOut": 0},
            ],
            "spans": [],
        })
    );
    let body = fs::read_to_string(&target).unwrap();
    for needle in IGNORED_SENTINELS.iter().chain(["99999", "88888"].iter()) {
        assert!(!body.contains(needle), "{needle} in published file");
    }
    // Absent stays absent: no zero fabricated for the first row's siblings.
    assert!(bundle["usage"][1].get("cacheReadTokens").is_none());
}

#[tokio::test]
async fn file_export_refuses_every_destination_it_must_not_write() {
    let fx = Fx::bare();
    fx.seed_usage(
        LEDGER_SESSION,
        &lines(&[usage_row(
            LEDGER_SESSION,
            1_700_000_000_001,
            Some("observed"),
            7,
            2,
            &[],
        )]),
    );
    let before = fx.data_snapshot();
    let out = fx.private.path().join("out");

    // existing regular file: never overwritten
    let existing = fx.out("existing.json");
    fs::write(&existing, b"KEEP").unwrap();
    assert_refused(
        &run(fx.export_file(LEDGER_SESSION, &existing)).await,
        1,
        &[],
    );
    assert_eq!(fs::read(&existing).unwrap(), b"KEEP");

    // symlink target (dangling and live): neither the link nor its target changes
    let victim = fx.out("victim.json");
    fs::write(&victim, b"VICTIM").unwrap();
    let live = fx.out("live-link.json");
    symlink(&victim, &live).unwrap();
    let dangling = fx.out("dangling-link.json");
    symlink(fx.out("never-created.json"), &dangling).unwrap();
    for link in [&live, &dangling] {
        assert_refused(&run(fx.export_file(LEDGER_SESSION, link)).await, 1, &[]);
    }
    assert_eq!(fs::read(&victim).unwrap(), b"VICTIM");
    assert!(!fx.out("never-created.json").exists());

    // missing parent: no mkdir
    let missing = fx.out("no-such-dir").join("bundle.json");
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &missing)).await, 1, &[]);
    assert!(!fx.out("no-such-dir").exists());

    // `-` is not stdout; a directory is not a file
    let mut cmd = fx.export_file(LEDGER_SESSION, Path::new("-"));
    cmd.current_dir(&out);
    assert_refused(&run(cmd).await, 1, &[]);
    assert!(!out.join("-").exists());
    let directory = fx.out("a-directory");
    fs::create_dir(&directory).unwrap();
    assert_refused(
        &run(fx.export_file(LEDGER_SESSION, &directory)).await,
        1,
        &[],
    );

    // inside an input authority
    let inside = fx.data.join("usage").join("planted.jsonl");
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &inside)).await, 1, &[]);
    assert!(!inside.exists());

    // parent writable by others
    let open_parent = fx.private.path().join("open");
    fs::create_dir(&open_parent).unwrap();
    fs::set_permissions(&open_parent, fs::Permissions::from_mode(0o777)).unwrap();
    let in_open = open_parent.join("bundle.json");
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &in_open)).await, 1, &[]);
    assert!(!in_open.exists());

    let leftovers: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let mut expected = [
        "a-directory",
        "dangling-link.json",
        "existing.json",
        "live-link.json",
        "victim.json",
    ];
    expected.sort_unstable();
    let mut leftovers = leftovers;
    leftovers.sort_unstable();
    assert_eq!(leftovers, expected, "stray temp or partial output");
    assert_eq!(before, fx.data_snapshot());
}

#[tokio::test]
async fn export_with_no_records_or_unsafe_source_fails_without_output() {
    let fx = Fx::bare();
    let target = fx.out("bundle.json");

    // unknown session, nothing on disk: fixed text, exit 1, no directories created
    let output = run(fx.export_file("unknown-session", &target)).await;
    assert_refused(&output, 1, &[]);
    assert!(text(&output).contains(NO_RECORDS), "{}", text(&output));
    assert!(!target.exists() && !fx.data.exists());

    let row = lines(&[usage_row(
        LEDGER_SESSION,
        1_700_000_000_001,
        Some("observed"),
        7,
        2,
        &[],
    )]);
    let usage = fx.seed_usage(LEDGER_SESSION, &row);
    let unrelated = fx.export_file("unrelated-session", &target);
    let output = run(unrelated).await;
    assert!(text(&output).contains(NO_RECORDS));
    assert_exit(&output, 1);

    // unsafe is not missing: group/other-writable, symlinked, hard-linked, FIFO, directory
    fs::set_permissions(&usage, fs::Permissions::from_mode(0o666)).unwrap();
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &target)).await, 1, &[]);
    assert!(!text(&run(fx.export_file(LEDGER_SESSION, &target)).await).contains(NO_RECORDS));
    fs::set_permissions(&usage, fs::Permissions::from_mode(0o644)).unwrap();

    let real = fx.data.join("usage").join("real.jsonl");
    fs::rename(&usage, &real).unwrap();
    symlink(&real, &usage).unwrap();
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &target)).await, 1, &[]);
    fs::remove_file(&usage).unwrap();
    fs::rename(&real, &usage).unwrap();

    fs::hard_link(&usage, fx.private.path().join("hard-link")).unwrap();
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &target)).await, 1, &[]);
    fs::remove_file(fx.private.path().join("hard-link")).unwrap();

    fs::remove_file(&usage).unwrap();
    fs::create_dir(&usage).unwrap();
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &target)).await, 1, &[]);
    fs::remove_dir(&usage).unwrap();

    assert!(!target.exists() && fx.out_is_empty());
}

#[tokio::test]
async fn corrupt_or_oversize_usage_rows_reject_the_whole_export() {
    let fx = Fx::bare();
    let target = fx.out("bundle.json");
    let good = usage_row(
        LEDGER_SESSION,
        1_700_000_000_001,
        Some("observed"),
        7,
        2,
        &[],
    );
    let good_line = good.to_string();
    let with = |from: &str, to: &str| good_line.replace(from, to);
    let mismatched = usage_row(
        "someone-else",
        1_700_000_000_001,
        Some("observed"),
        7,
        2,
        &[],
    );

    let bad: Vec<(&str, Vec<String>)> = vec![
        (
            "blank line",
            vec![good_line.clone(), String::new(), good_line.clone()],
        ),
        (
            "not json",
            vec![good_line.clone(), "S23_8_RAW {nope".into()],
        ),
        ("non-object", vec![good_line.clone(), "[1,2]".into()]),
        (
            "duplicate key",
            vec![with("\"tokensIn\":7", "\"tokensIn\":7,\"tokensIn\":8")],
        ),
        (
            "negative count",
            vec![with("\"tokensIn\":7", "\"tokensIn\":-1")],
        ),
        (
            "fractional count",
            vec![with("\"tokensIn\":7", "\"tokensIn\":1.5")],
        ),
        (
            "u32 overflow",
            vec![with("\"tokensIn\":7", "\"tokensIn\":4294967296")],
        ),
        (
            "string count",
            vec![with("\"tokensIn\":7", "\"tokensIn\":\"7\"")],
        ),
        (
            "unknown provenance",
            vec![with("\"observed\"", "\"S23_8_ENUM\"")],
        ),
        ("ledger session mismatch", vec![mismatched.to_string()]),
        (
            "timestamp overflow",
            vec![with("1700000000001", "9223372036854775807")],
        ),
        ("zero timestamp", vec![with("1700000000001", "0")]),
        (
            "nested array count",
            vec![with("\"tokensIn\":7", "\"tokensIn\":[7]")],
        ),
        (
            "usage as array",
            vec![{
                let mut row = good.clone();
                row["usage"] = json!([7, 2]);
                row.to_string()
            }],
        ),
        (
            "array in optional count",
            vec![with(
                "\"tokensOut\":2",
                "\"tokensOut\":2,\"reasoningTokens\":[1]",
            )],
        ),
    ];
    for (name, rows) in bad {
        fx.seed_usage(LEDGER_SESSION, &rows);
        let before = fx.data_snapshot();
        let output = run(fx.export_file(LEDGER_SESSION, &target)).await;
        assert_refused(&output, 1, &[]);
        assert!(!text(&output).contains(NO_RECORDS), "{name}");
        assert!(
            !target.exists() && fx.out_is_empty(),
            "{name}: partial output"
        );
        assert_eq!(
            before,
            fx.data_snapshot(),
            "{name}: input repaired or changed"
        );
    }

    // row cap: 4096 accepted, 4097 rejected
    let fixed: Vec<String> = (0..4096)
        .map(|i| {
            usage_row(
                LEDGER_SESSION,
                1_700_000_000_000 + i,
                Some("observed"),
                1,
                1,
                &[],
            )
            .to_string()
        })
        .collect();
    fx.seed_usage(LEDGER_SESSION, &fixed);
    let output = run(fx.export_file(LEDGER_SESSION, &target)).await;
    assert_exit(&output, 0);
    assert_eq!(
        assert_file_published(&target)["usage"]
            .as_array()
            .unwrap()
            .len(),
        4096
    );
    fs::remove_file(&target).unwrap();
    let mut over = fixed.clone();
    over.push(good_line.clone());
    fx.seed_usage(LEDGER_SESSION, &over);
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &target)).await, 1, &[]);
    assert!(!target.exists());

    // per-line cap and file-size cap
    let pad = format!(
        "{{\"padding\":\"{}\",{}",
        "x".repeat(64 * 1024),
        &good_line[1..]
    );
    fx.seed_usage(LEDGER_SESSION, &[pad]);
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &target)).await, 1, &[]);
    let padded = format!(
        "{{\"padding\":\"{}\",{}",
        "x".repeat(15 * 1024),
        &good_line[1..]
    );
    fx.seed_usage(LEDGER_SESSION, &vec![padded; 300]);
    assert_refused(&run(fx.export_file(LEDGER_SESSION, &target)).await, 1, &[]);
    assert!(!target.exists() && fx.out_is_empty());
}

#[cfg(not(feature = "otlp-http"))]
#[tokio::test]
async fn otlp_endpoint_without_the_feature_fails_fixed_and_sends_nothing() {
    let fx = Fx::bare();
    fx.seed_usage(
        LEDGER_SESSION,
        &lines(&[usage_row(
            LEDGER_SESSION,
            1_700_000_000_001,
            Some("observed"),
            7,
            2,
            &[],
        )]),
    );
    let (listener, port) = idle_listener();
    let before = fx.data_snapshot();
    let mut cmd = fx.cmd();
    cmd.args(["export", "--session-id", LEDGER_SESSION, "--otlp-endpoint"])
        .arg(format!("https://127.0.0.1:{port}"));
    let output = run(cmd).await;
    assert_refused(&output, 1, &[]);
    assert!(
        text(&output)
            .contains("OTLP/HTTP unavailable in this build; use --file or enable otlp-http"),
        "{}",
        text(&output)
    );
    assert_idle(&listener);
    assert_eq!(before, fx.data_snapshot());
}

#[cfg(feature = "otlp-http")]
#[tokio::test]
async fn invalid_otlp_destinations_are_refused_before_any_transport() {
    let fx = Fx::bare();
    fx.seed_usage(
        LEDGER_SESSION,
        &lines(&[usage_row(
            LEDGER_SESSION,
            1_700_000_000_001,
            Some("observed"),
            7,
            2,
            &[],
        )]),
    );
    let (listener, port) = idle_listener();
    let before = fx.data_snapshot();
    let host = format!("127.0.0.1:{port}");
    for endpoint in [
        format!("http://{host}"),
        format!("https://S23_8_ARGV_SENTINEL_user@{host}"),
        format!("https://@{host}"),
        format!("https://user:S23_8_ARGV_SENTINEL@{host}"),
        format!("https://{host}/v1/logs"),
        format!("https://{host}/S23_8_ARGV_SENTINEL"),
        format!("https://{host}?S23_8_ARGV_SENTINEL=1"),
        format!("https://{host}#S23_8_ARGV_SENTINEL"),
        format!("ftp://{host}"),
        format!("wss://{host}"),
        host.clone(),
        String::new(),
    ] {
        let mut cmd = fx.cmd();
        cmd.args(["export", "--session-id", LEDGER_SESSION, "--otlp-endpoint"])
            .arg(&endpoint);
        let output = run(cmd).await;
        let code = output.status.code();
        assert!(matches!(code, Some(1) | Some(2)), "{endpoint:?}: {code:?}");
        assert_refused(&output, code.unwrap(), &[]);
    }
    assert_idle(&listener);
    assert_eq!(before, fx.data_snapshot());
}

// ───────────────────────── real run: consent, span, W1/W2/W3 ─────────────────────────

#[cfg(feature = "ollama")]
mod recorded {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    const MODEL: &str = "w238-model-sentinel";
    const PROMPT_WORD: &str = "blue";

    pub struct Ask {
        pub fx: Fx,
        pub server: MockServer,
    }

    impl Ask {
        pub async fn new() -> Self {
            Self::with_chat_budget(1).await
        }

        /// `budget` scripted chat replies; only the flagged-then-unflagged
        /// restart scenario needs more than one.
        pub async fn with_chat_budget(budget: u64) -> Self {
            // Workspace fixtures stay outside the private storage (session-storage
            // disjointness); data and output live in an owner-private tempdir under
            // HOME or, when set, `RUSTAIN_TRACE_TEST_HOME`.
            let private = private_tempdir();
            let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
            for dir in ["home", "workspace", "config"] {
                fs::create_dir(root.path().join(dir)).unwrap();
            }
            let server = MockServer::start().await;
            let config = format!(
                "model = {MODEL:?}\n[provider.ollama]\nprovider_id = \"ollama\"\n\
                 model_id = {MODEL:?}\napi_key_env = \"\"\nsupports_tools = true\n\
                 discover_models = false\nbase_url = {:?}\n",
                server.uri()
            );
            fs::write(root.path().join("config/config.toml"), config).unwrap();
            Mock::given(method("GET"))
                .and(path("/api/tags"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
                .mount(&server)
                .await;
            let reply = format!(
                "{}\n",
                json!({"model": MODEL, "done": true, "done_reason": "stop",
                       "message": {"role": "assistant", "content": "ok"},
                       "prompt_eval_count": 7, "eval_count": 2})
            );
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(reply, "application/x-ndjson"),
                )
                .up_to_n_times(budget)
                .mount(&server)
                .await;
            Self {
                fx: Fx::with_private(root, private),
                server,
            }
        }

        /// Returns the structured ask document.
        pub async fn ask(&self, flagged: bool) -> (Value, Output) {
            let mut cmd = self.fx.cmd();
            if flagged {
                cmd.arg("--record-local-traces");
            }
            cmd.args([
                "ask",
                "--output-format",
                "json",
                &format!("say {PROMPT_WORD}"),
            ]);
            let output = run(cmd).await;
            assert_exit(&output, 0);
            let doc: Value = serde_json::from_slice(&output.stdout).expect("ask JSON on stdout");
            (doc, output)
        }

        pub async fn chat_posts(&self) -> usize {
            self.server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/chat")
                .count()
        }

        pub fn sinks_are_free_of_run_identity(&self, session: &str, body: &str) {
            for needle in [
                PROMPT_WORD,
                MODEL,
                "ollama",
                session,
                "127.0.0.1",
                "workspace",
            ] {
                assert!(!body.contains(needle), "{needle:?} in a sink: {body}");
            }
        }
    }

    fn is_lower_hex(value: &str, len: usize) -> bool {
        value.len() == len
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && value.bytes().any(|b| b != b'0')
    }

    fn is_canonical_decimal(value: &str) -> bool {
        !value.is_empty()
            && value.bytes().all(|b| b.is_ascii_digit())
            && (value == "0" || !value.starts_with('0'))
            && value != "0"
            && value.parse::<u64>().is_ok()
    }

    /// The one recorded span line and its parsed form, with AC3/AC5 checks.
    pub fn recorded_span(fx: &Fx, session: &str) -> (String, Value) {
        let dir = fx.data.join("traces");
        assert_eq!(
            or_report(fx, fs::metadata(&dir)).permissions().mode() & 0o777,
            0o700,
            "{}",
            store_report::store_report(&fx.data)
        );
        let file = fx.trace_path(session);
        assert_eq!(
            or_report(fx, fs::metadata(&file)).permissions().mode() & 0o777,
            0o600,
            "{}",
            store_report::store_report(&fx.data)
        );
        assert_eq!(
            or_report(fx, fs::read_dir(&dir)).count(),
            1,
            "{}",
            store_report::store_report(&fx.data)
        );
        let raw = or_report(fx, fs::read_to_string(&file));
        assert!(
            raw.ends_with('\n') && raw.matches('\n').count() == 1,
            "one LF-terminated row: {raw:?}"
        );
        assert!(raw.len() <= 512, "line cap");
        let span: Value = serde_json::from_str(raw.trim_end()).unwrap();
        check_span_shape(&span);
        assert_eq!(span["outcome"], "ok");
        (raw, span)
    }

    fn check_span_shape(span: &Value) {
        let mut keys: Vec<_> = span.as_object().unwrap().keys().cloned().collect();
        keys.sort();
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
            ]
        );
        assert_eq!(span["v"], 1);
        assert_eq!(span["name"], "rustain.provider.stream_completion");
        assert!(
            is_lower_hex(span["traceId"].as_str().unwrap(), 32),
            "{span}"
        );
        assert!(is_lower_hex(span["spanId"].as_str().unwrap(), 16), "{span}");
        let start = span["startUnixNano"].as_str().unwrap();
        let end = span["endUnixNano"].as_str().unwrap();
        assert!(
            is_canonical_decimal(start) && is_canonical_decimal(end),
            "{span}"
        );
        assert!(end.parse::<u64>().unwrap() >= start.parse::<u64>().unwrap());
    }

    pub fn ledger_row(fx: &Fx, session: &str) -> Value {
        let raw = fs::read_to_string(fx.usage_path(session)).unwrap();
        assert_eq!(raw.lines().count(), 1, "one admitted call, one row");
        serde_json::from_str(raw.trim_end()).unwrap()
    }

    // ── W1: consent ──

    #[tokio::test]
    async fn trace_is_recorded_only_when_the_run_is_flagged() {
        let on = Ask::with_chat_budget(2).await;
        let off = Ask::new().await;
        let (doc_on, out_on) = on.ask(true).await;
        let (doc_off, _) = off.ask(false).await;
        assert_eq!(on.chat_posts().await, 1);
        assert_eq!(off.chat_posts().await, 1);

        // Unflagged: usage only, no trace path, directory, or file at all.
        let sid_off = doc_off["session_id"].as_str().unwrap();
        assert!(off.fx.usage_path(sid_off).is_file());
        assert!(!off.fx.data.join("traces").exists(), "default-on recording");

        // Flagged: both, and the structured result does not change shape.
        let sid_on = doc_on["session_id"].as_str().unwrap();
        assert!(on.fx.usage_path(sid_on).is_file());
        let (raw, _) = recorded_span(&on.fx, sid_on);
        on.sinks_are_free_of_run_identity(sid_on, &raw);
        let keys =
            |doc: &Value| -> Vec<String> { doc.as_object().unwrap().keys().cloned().collect() };
        assert_eq!(keys(&doc_on), keys(&doc_off));
        assert_eq!(doc_on["usage"], doc_off["usage"]);
        assert!(!String::from_utf8_lossy(&out_on.stderr).contains(PROMPT_WORD));
        // Restart without the flag resets consent: a new unflagged run in the same
        // data dir adds no span and leaves the earlier trace byte-identical.
        let trace_file = on.fx.trace_path(sid_on);
        let before = or_report(&on.fx, fs::read(&trace_file));
        let (again, _) = on.ask(false).await;
        assert_eq!(on.chat_posts().await, 2, "exactly the two scripted runs");
        let sid_again = again["session_id"].as_str().unwrap();
        assert_ne!(sid_again, sid_on);
        assert!(on.fx.usage_path(sid_again).is_file());
        assert_eq!(
            or_report(&on.fx, fs::read(&trace_file)),
            before,
            "trace rewritten"
        );
        let rows: Vec<_> = or_report(&on.fx, fs::read_dir(on.fx.data.join("traces")))
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(rows, [trace_file.file_name().unwrap()], "new trace row");
    }

    // ── W2/W3: native file export of the real span and ledger row ──

    #[tokio::test]
    async fn file_export_matches_the_recorded_span_and_ledger_row() {
        let ask = Ask::new().await;
        let (doc, _) = ask.ask(true).await;
        let sid = doc["session_id"].as_str().unwrap().to_owned();
        let (_, span) = recorded_span(&ask.fx, &sid);
        let row = ledger_row(&ask.fx, &sid);
        assert_eq!(row["usage"]["tokensIn"], 7);
        assert_eq!(row["usage"]["tokensOut"], 2);
        assert_eq!(row["provenance"], "observed");
        // An unrelated session in the same stores is excluded.
        ask.fx.seed_usage(
            "other-session",
            &lines(&[usage_row(
                "other-session",
                1_700_000_000_009,
                Some("observed"),
                99_999,
                88_888,
                &[],
            )]),
        );
        let (proxy, port) = idle_listener();
        let before = ask.fx.data_snapshot();
        let target = ask.fx.out("bundle.json");
        let mut cmd = ask.fx.export_file(&sid, &target);
        point_proxies_at(&mut cmd, port);
        let output = run(cmd).await;
        assert_exit_in(&output, 0, &ask.fx);
        assert!(output.stderr.is_empty(), "{}", text(&output));
        assert_idle(&proxy);
        assert_eq!(before, ask.fx.data_snapshot(), "export touched its sources");
        assert_eq!(ask.chat_posts().await, 1, "export made a provider call");

        let bundle = assert_file_published(&target);
        assert_eq!(
            bundle,
            json!({"v": 1, "usage": [expect_usage(&row, "observed")], "spans": [span]})
        );
        let body = fs::read_to_string(&target).unwrap();
        ask.sinks_are_free_of_run_identity(&sid, &body);
        for needle in ["99999", "88888"] {
            assert!(!body.contains(needle));
        }
        let all = text(&output);
        ask.sinks_are_free_of_run_identity(&sid, &all);

        // Provenance is copied, never promoted (rewrite a copy of the real row).
        let raw = fs::read_to_string(ask.fx.usage_path(&sid)).unwrap();
        for (from, expect) in [("\"provenance\":\"observed\"", "unknown")] {
            fs::write(
                ask.fx.usage_path(&sid),
                raw.replace(from, "\"provenance\":\"unknown\""),
            )
            .unwrap();
            let t = ask.fx.out("unknown.json");
            assert_exit(&run(ask.fx.export_file(&sid, &t)).await, 0);
            assert_eq!(assert_file_published(&t)["usage"][0]["provenance"], expect);
        }
        let legacy = raw.replace(",\"provenance\":\"observed\"", "");
        assert_ne!(legacy, raw, "provenance key not found to strip");
        fs::write(ask.fx.usage_path(&sid), &legacy).unwrap();
        let t = ask.fx.out("legacy.json");
        assert_exit(&run(ask.fx.export_file(&sid, &t)).await, 0);
        assert_eq!(
            assert_file_published(&t)["usage"][0]["provenance"],
            "legacy"
        );

        // Trace-only, then neither.
        fs::remove_file(ask.fx.usage_path(&sid)).unwrap();
        let t = ask.fx.out("trace-only.json");
        assert_exit(&run(ask.fx.export_file(&sid, &t)).await, 0);
        let trace_only = assert_file_published(&t);
        assert_eq!(trace_only["usage"], json!([]));
        assert_eq!(trace_only["spans"], json!([span]));
        fs::remove_file(ask.fx.trace_path(&sid)).unwrap();
        let t = ask.fx.out("neither.json");
        let output = run(ask.fx.export_file(&sid, &t)).await;
        assert_exit(&output, 1);
        assert!(text(&output).contains(NO_RECORDS));
        assert!(!t.exists());
    }

    #[tokio::test]
    async fn unflagged_export_is_usage_only() {
        let ask = Ask::new().await;
        let (doc, _) = ask.ask(false).await;
        let sid = doc["session_id"].as_str().unwrap();
        let row = ledger_row(&ask.fx, sid);
        let target = ask.fx.out("bundle.json");
        assert_exit(&run(ask.fx.export_file(sid, &target)).await, 0);
        assert_eq!(
            assert_file_published(&target),
            json!({"v": 1, "usage": [expect_usage(&row, "observed")], "spans": []})
        );
        assert!(
            !ask.fx.data.join("traces").exists(),
            "export created a trace directory"
        );
    }

    #[tokio::test]
    async fn damaged_or_unsafe_trace_stores_reject_the_whole_export() {
        let ask = Ask::new().await;
        let (doc, _) = ask.ask(true).await;
        let sid = doc["session_id"].as_str().unwrap().to_owned();
        let (raw, span) = recorded_span(&ask.fx, &sid);
        let trace = ask.fx.trace_path(&sid);
        let target = ask.fx.out("bundle.json");
        let line = raw.trim_end().to_owned();
        let trace_id = span["traceId"].as_str().unwrap().to_owned();
        let with = |from: &str, to: &str| {
            let edited = line.replace(from, to);
            assert_ne!(edited, line, "edit {from:?} did not apply");
            format!("{edited}\n")
        };
        let extra = format!(
            "{},\"S23_8_EXTRA\":\"S23_8_EXTRA\"}}\n",
            &line[..line.len() - 1]
        );
        let start_nano = span["startUnixNano"].as_str().unwrap().to_owned();
        let cases: Vec<(&str, String)> = vec![
            ("extra field", extra),
            ("unsupported version", with("\"v\":1", "\"v\":2")),
            (
                "unknown outcome",
                with("\"outcome\":\"ok\"", "\"outcome\":\"S23_8_ENUM\""),
            ),
            (
                "wrong name",
                with("rustain.provider.stream_completion", "S23_8_NAME"),
            ),
            (
                "upper-case trace id",
                with(
                    &trace_id,
                    &trace_id
                        .to_uppercase()
                        .replace(|c: char| c.is_ascii_digit(), "A"),
                ),
            ),
            ("zero trace id", with(&trace_id, &"0".repeat(32))),
            ("short trace id", with(&trace_id, &trace_id[..31])),
            (
                "numeric start",
                with(
                    &format!("\"startUnixNano\":\"{start_nano}\""),
                    &format!("\"startUnixNano\":{start_nano}"),
                ),
            ),
            (
                "leading-zero string start",
                with("\"startUnixNano\":\"", "\"startUnixNano\":\"0"),
            ),
            ("duplicate key", with("\"v\":1", "\"v\":1,\"v\":1")),
            ("torn: no final LF", line.clone()),
            ("blank row", format!("{line}\n\n")),
            ("not json", "S23_8_RAW {nope\n".to_owned()),
            ("oversize row", format!("{}{}\n", line, " ".repeat(600))),
            (
                "2049 rows",
                line.clone() + "\n" + &format!("{line}\n").repeat(2048),
            ),
        ];
        for (name, content) in cases {
            fs::write(&trace, &content).unwrap();
            let before = ask.fx.data_snapshot();
            let output = run(ask.fx.export_file(&sid, &target)).await;
            assert_refused(
                &output,
                1,
                &["S23_8_EXTRA", "S23_8_ENUM", "S23_8_NAME", "S23_8_RAW"],
            );
            assert!(
                !text(&output).contains(NO_RECORDS),
                "{name}: damaged != empty"
            );
            assert!(
                !target.exists() && ask.fx.out_is_empty(),
                "{name}: partial output"
            );
            assert_eq!(
                before,
                ask.fx.data_snapshot(),
                "{name}: source repaired or changed"
            );
        }
        // end before start
        let (start, end) = (
            span["startUnixNano"].as_str().unwrap(),
            span["endUnixNano"].as_str().unwrap(),
        );
        let swapped = line
            .replace(
                &format!("\"startUnixNano\":\"{start}\""),
                "\"startUnixNano\":\"@S\"",
            )
            .replace(
                &format!("\"endUnixNano\":\"{end}\""),
                &format!("\"endUnixNano\":\"{start}\""),
            )
            .replace(
                "\"startUnixNano\":\"@S\"",
                &format!("\"startUnixNano\":\"{end}\""),
            );
        if start != end {
            fs::write(&trace, format!("{swapped}\n")).unwrap();
            assert_refused(&run(ask.fx.export_file(&sid, &target)).await, 1, &[]);
            assert!(!target.exists());
        }

        // unsafe stores: mode, hard link, symlink, directory mode
        fs::write(&trace, format!("{line}\n")).unwrap();
        fs::set_permissions(&trace, fs::Permissions::from_mode(0o666)).unwrap();
        assert_refused(&run(ask.fx.export_file(&sid, &target)).await, 1, &[]);
        fs::set_permissions(&trace, fs::Permissions::from_mode(0o600)).unwrap();
        let link = ask.fx.private.path().join("trace-hard-link");
        fs::hard_link(&trace, &link).unwrap();
        assert_refused(&run(ask.fx.export_file(&sid, &target)).await, 1, &[]);
        fs::remove_file(&link).unwrap();
        let real = ask.fx.data.join("traces").join("real.jsonl");
        fs::rename(&trace, &real).unwrap();
        symlink(&real, &trace).unwrap();
        assert_refused(&run(ask.fx.export_file(&sid, &target)).await, 1, &[]);
        fs::remove_file(&trace).unwrap();
        fs::rename(&real, &trace).unwrap();
        let dir = ask.fx.data.join("traces");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert_refused(&run(ask.fx.export_file(&sid, &target)).await, 1, &[]);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!target.exists() && ask.fx.out_is_empty());

        // And the intact store still exports: the refusals above were about the damage.
        assert_exit(&run(ask.fx.export_file(&sid, &target)).await, 0);
        assert_eq!(assert_file_published(&target)["spans"][0], span);
    }

    // ── W2: provider-operation outcomes through the real `ask` entrypoint ──

    const PRICED: &str = "[pricing.w238-model-sentinel]\ninput_per_million = 1000000.0\n\
                          output_per_million = 2000000.0\n";
    const PRICED_DAILY: &str = "[pricing.w238-model-sentinel]\ninput_per_million = 1000000.0\n\
                                output_per_million = 2000000.0\n[budget]\ndaily_limit_usd = 5.0\n";

    fn fixture(kind: &str, base_url: &str, extra: &str) -> Fx {
        let private = private_tempdir();
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        for dir in ["home", "workspace", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let config = format!(
            "model = {MODEL:?}\n[provider.{kind}]\nprovider_id = {kind:?}\n\
             model_id = {MODEL:?}\napi_key_env = \"\"\nsupports_tools = true\n\
             discover_models = false\nbase_url = {base_url:?}\n{extra}"
        );
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        Fx::with_private(root, private)
    }

    fn ask_cmd(fx: &Fx, flags: &[&str]) -> Command {
        let mut cmd = fx.cmd();
        cmd.arg("--record-local-traces")
            .args(["ask", "--output-format", "json"])
            .arg(format!("say {PROMPT_WORD}"))
            .args(flags);
        cmd
    }

    /// Runs `cmd` as an owned child: on timeout it is killed and reaped, then the test
    /// fails. Output is collected from the pipes.
    async fn run_owned(cmd: Command, limit: Duration) -> Output {
        use tokio::io::AsyncReadExt;
        let mut cmd = tokio::process::Command::from(cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().expect("launch CLI");
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let finished = tokio::time::timeout(limit, async {
            let (_, _, status) = tokio::join!(
                stdout.read_to_end(&mut out),
                stderr.read_to_end(&mut err),
                child.wait()
            );
            status
        })
        .await;
        match finished {
            Ok(status) => Output {
                status: status.expect("wait for CLI"),
                stdout: out,
                stderr: err,
            },
            Err(_) => {
                let _ = child.kill().await;
                panic!("CLI did not exit within {limit:?}; killed and reaped");
            }
        }
    }

    /// The one session the failed run persisted before its first provider call, read
    /// through `rustain session list`, independent of the trace and ledger file names.
    async fn persisted_session(fx: &Fx) -> String {
        let mut cmd = fx.cmd();
        cmd.args(["session", "list", "--json"]);
        let output = run_owned(cmd, Duration::from_secs(60)).await;
        assert_exit(&output, 0);
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        let sessions = doc["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{doc}");
        sessions[0]["id"].as_str().unwrap().to_owned()
    }

    struct Scripted {
        fx: Fx,
        server: MockServer,
        chat_path: &'static str,
    }

    impl Scripted {
        async fn ollama(extra: &str) -> Self {
            Self::new("ollama", "/api/chat", "/api/tags", "", extra).await
        }

        #[cfg(feature = "openai")]
        async fn openai(extra: &str) -> Self {
            Self::new(
                "openai-compatible",
                "/v1/chat/completions",
                "/v1/models",
                "/v1",
                extra,
            )
            .await
        }

        async fn new(
            kind: &str,
            chat_path: &'static str,
            readiness: &str,
            suffix: &str,
            extra: &str,
        ) -> Self {
            let server = MockServer::start().await;
            let fx = fixture(kind, &format!("{}{suffix}", server.uri()), extra);
            Mock::given(method("GET"))
                .and(path(readiness))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"models": [], "data": []})),
                )
                .mount(&server)
                .await;
            Self {
                fx,
                server,
                chat_path,
            }
        }

        async fn respond(&self, template: ResponseTemplate) {
            Mock::given(method("POST"))
                .and(path(self.chat_path))
                .respond_with(template)
                .mount(&self.server)
                .await;
        }

        async fn ask(&self, flags: &[&str]) -> Output {
            run_owned(ask_cmd(&self.fx, flags), Duration::from_secs(60)).await
        }

        async fn chat_posts(&self) -> usize {
            self.server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "POST" && r.url.path() == self.chat_path)
                .count()
        }
    }

    /// The session of the one recorded trace file.
    fn only_trace_session(fx: &Fx) -> String {
        let names: Vec<_> = or_report(fx, fs::read_dir(fx.data.join("traces")))
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            names.len(),
            1,
            "{names:?}\n{}",
            store_report::store_report(&fx.data)
        );
        names[0].strip_suffix(".jsonl").unwrap().to_owned()
    }

    /// Every recorded span of the session, each checked against the closed row shape.
    fn span_rows(fx: &Fx, session: &str) -> Vec<Value> {
        let dir = fx.data.join("traces");
        assert_eq!(
            or_report(fx, fs::metadata(&dir)).permissions().mode() & 0o777,
            0o700,
            "{}",
            store_report::store_report(&fx.data)
        );
        assert_eq!(
            or_report(fx, fs::metadata(fx.trace_path(session)))
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "{}",
            store_report::store_report(&fx.data)
        );
        let raw = or_report(fx, fs::read_to_string(fx.trace_path(session)));
        let rows: Vec<Value> = raw
            .split_inclusive('\n')
            .map(|line| {
                assert!(line.ends_with('\n') && line.len() <= 512, "{line:?}");
                let span: Value = serde_json::from_str(line.trim_end()).unwrap();
                check_span_shape(&span);
                span
            })
            .collect();
        assert!(!rows.is_empty());
        rows
    }

    fn ledger_rows(fx: &Fx, session: &str) -> Vec<Value> {
        let file = fx.usage_path(session);
        if !file.exists() {
            return Vec::new();
        }
        fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                assert_eq!(row["sessionId"], session);
                row
            })
            .collect()
    }

    /// Binds the real recorded spans and ledger rows of `session` to the native file
    /// export of that session; returns the published bundle.
    async fn bound(fx: &Fx, session: &str, extra_needles: &[&str]) -> Value {
        assert_eq!(
            only_trace_session(fx),
            session,
            "trace key is not the independently known session"
        );
        let spans = span_rows(fx, session);
        let usage: Vec<Value> = ledger_rows(fx, session)
            .iter()
            .map(|row| expect_usage(row, row["provenance"].as_str().unwrap_or("legacy")))
            .collect();
        let before = fx.data_snapshot();
        let target = fx.out("bound.json");
        let output = run_owned(fx.export_file(session, &target), Duration::from_secs(60)).await;
        assert_exit_in(&output, 0, fx);
        assert!(output.stderr.is_empty(), "{}", text(&output));
        assert_eq!(before, fx.data_snapshot(), "export touched its sources");
        let bundle = assert_file_published(&target);
        assert_eq!(bundle, json!({"v": 1, "usage": usage, "spans": spans}));
        let body = fs::read_to_string(&target).unwrap();
        for needle in [PROMPT_WORD, MODEL, session, "127.0.0.1", "workspace"]
            .iter()
            .chain(extra_needles)
        {
            assert!(!body.contains(needle), "{needle:?} in export: {body}");
        }
        bundle
    }

    fn outcomes(bundle: &Value) -> Vec<&str> {
        bundle["spans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|span| span["outcome"].as_str().unwrap())
            .collect()
    }

    /// One usage row whose counters were never observed: `unknown`, not an observed zero.
    fn assert_unknown_zero(bundle: &Value) {
        let usage = bundle["usage"].as_array().unwrap();
        assert_eq!(usage.len(), 1, "{bundle}");
        assert_eq!(usage[0]["provenance"], "unknown");
        assert_eq!(usage[0]["tokensIn"], 0);
        assert_eq!(usage[0]["tokensOut"], 0);
    }

    #[tokio::test]
    async fn w2_open_failure_records_provider_error_with_unknown_zero_usage() {
        let ask = Scripted::ollama("").await;
        ask.respond(ResponseTemplate::new(400).set_body_raw("S23_8_PROVIDER_BODY", "text/plain"))
            .await;
        let output = ask.ask(&[]).await;
        assert_exit(&output, 1);
        assert!(
            !text(&output).contains("Stream read error:"),
            "an open failure is not a forwarded stream error: {}",
            text(&output)
        );
        assert_eq!(ask.chat_posts().await, 1);
        let sid = persisted_session(&ask.fx).await;
        let bundle = bound(&ask.fx, &sid, &["S23_8_PROVIDER_BODY"]).await;
        assert_eq!(outcomes(&bundle), ["provider_error"]);
        assert_unknown_zero(&bundle);
    }

    #[derive(Clone, Copy)]
    enum Mode {
        /// Declare a long body, send one partial line, close.
        Truncate,
        /// Read the chat request, then hold the connection until the peer closes.
        Hold,
    }

    #[derive(Default)]
    struct Counts {
        chats: std::sync::atomic::AtomicUsize,
        tags: std::sync::atomic::AtomicUsize,
        unexpected: std::sync::atomic::AtomicUsize,
    }

    /// Loopback Ollama double with owned, bounded socket handlers: at most 16 accepted
    /// connections, every read bounded by a 100 ms poll, a stop flag and a 30 s ceiling;
    /// `shutdown` joins the acceptor and every handler.
    struct RawProvider {
        port: u16,
        counts: std::sync::Arc<Counts>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl RawProvider {
        fn start(mode: Mode) -> Self {
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let counts = Arc::new(Counts::default());
            let stop = Arc::new(AtomicBool::new(false));
            let (counts_in, stop_in) = (counts.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                let mut handlers = Vec::new();
                for conn in listener.incoming() {
                    if stop_in.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(conn) = conn else { continue };
                    if handlers.len() >= 16 {
                        continue;
                    }
                    let (counts, stop) = (counts_in.clone(), stop_in.clone());
                    handlers.push(std::thread::spawn(move || {
                        Self::serve(conn, mode, &counts, &stop)
                    }));
                }
                for handler in handlers {
                    let _ = handler.join();
                }
            });
            Self {
                port,
                counts,
                stop,
                thread: Some(thread),
            }
        }

        fn url(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }

        /// Reads more bytes; false on EOF, error, stop or the 30 s ceiling.
        fn fill(
            conn: &mut std::net::TcpStream,
            buf: &mut Vec<u8>,
            stop: &std::sync::atomic::AtomicBool,
            limit: std::time::Instant,
        ) -> bool {
            use std::io::{ErrorKind, Read};
            let mut chunk = [0u8; 1024];
            loop {
                if stop.load(std::sync::atomic::Ordering::SeqCst)
                    || std::time::Instant::now() > limit
                {
                    return false;
                }
                match conn.read(&mut chunk) {
                    Ok(0) => return false,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        return true;
                    }
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(_) => return false,
                }
            }
        }

        fn serve(
            mut conn: std::net::TcpStream,
            mode: Mode,
            counts: &Counts,
            stop: &std::sync::atomic::AtomicBool,
        ) {
            use std::io::Write;
            use std::sync::atomic::Ordering::SeqCst;
            let _ = conn.set_read_timeout(Some(Duration::from_millis(100)));
            let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
            let limit = std::time::Instant::now() + Duration::from_secs(30);
            let mut buf = Vec::new();
            let head_end = loop {
                if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                if !Self::fill(&mut conn, &mut buf, stop, limit) {
                    return;
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            while buf.len() < head_end + length {
                if !Self::fill(&mut conn, &mut buf, stop, limit) {
                    return;
                }
            }
            if head.starts_with("get /api/tags ") {
                counts.tags.fetch_add(1, SeqCst);
                let body = "{\"models\":[]}";
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            } else if head.starts_with("post /api/chat ") {
                counts.chats.fetch_add(1, SeqCst);
                match mode {
                    Mode::Truncate => {
                        let line = format!(
                            "{}\n",
                            json!({"model": MODEL, "done": false,
                                   "message": {"role": "assistant", "content": "par"}})
                        );
                        let _ = write!(
                            conn,
                            "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\n\
                             content-length: 65536\r\nconnection: close\r\n\r\n{line}"
                        );
                    }
                    Mode::Hold => {
                        // Hold until the client closes (its deadline fired) or stop.
                        buf.clear();
                        while Self::fill(&mut conn, &mut buf, stop, limit) {
                            buf.clear();
                        }
                        return;
                    }
                }
            } else {
                counts.unexpected.fetch_add(1, SeqCst);
                return;
            }
            let _ = conn.flush();
            let _ = conn.shutdown(std::net::Shutdown::Write);
        }

        /// Stops accepting, ends every handler and joins them all.
        fn shutdown(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
                let _ = thread.join();
            }
        }

        /// Joins everything, then returns (chat POSTs, unexpected requests).
        fn finish(mut self) -> (usize, usize) {
            self.shutdown();
            (
                self.counts.chats.load(std::sync::atomic::Ordering::SeqCst),
                self.counts
                    .unexpected
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
        }
    }

    impl Drop for RawProvider {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    #[tokio::test]
    async fn w2_forwarded_transport_error_records_provider_error_with_unknown_zero_usage() {
        let provider = RawProvider::start(Mode::Truncate);
        let fx = fixture("ollama", &provider.url(), "");
        let output = run_owned(ask_cmd(&fx, &[]), Duration::from_secs(60)).await;
        assert_exit(&output, 1);
        assert!(
            text(&output).contains("Stream read error:"),
            "the body-read failure was not forwarded: {}",
            text(&output)
        );
        let sid = persisted_session(&fx).await;
        let bundle = bound(&fx, &sid, &[]).await;
        assert_eq!(outcomes(&bundle), ["provider_error"]);
        assert_unknown_zero(&bundle);
        assert_eq!(provider.finish(), (1, 0), "exactly one POST /api/chat");
    }

    /// openai-compatible route: a role-only frame and then a clean EOF, with no finish
    /// reason and no visible output, reaches the runtime without any terminal chunk. The
    /// generic openai-compatible profile has no stream-resilience policy (`resilience()`
    /// is `None`; only OpenRouter and Copilot Chat routes re-issue), so there is exactly
    /// one POST and no retry.
    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn w2_eof_without_a_terminal_records_incomplete_with_unknown_zero_usage() {
        let ask = Scripted::openai("").await;
        let frame = json!({"choices": [{"index": 0, "delta": {"role": "assistant"}}]});
        ask.respond(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {frame}\n\n"), "text/event-stream"),
        )
        .await;
        assert_exit(&ask.ask(&[]).await, 1);
        assert_eq!(ask.chat_posts().await, 1, "no retry policy on this profile");
        let sid = persisted_session(&ask.fx).await;
        let bundle = bound(&ask.fx, &sid, &["openai"]).await;
        assert_eq!(outcomes(&bundle), ["incomplete"]);
        assert_unknown_zero(&bundle);
    }

    #[tokio::test]
    async fn w2_deadline_against_a_held_admitted_request_records_deadline() {
        // The deadline fires either way, but a span exists only if the held request was admitted
        // first, so the budget has to outlast the child's start-up on a slow runner.
        for (extra, flags, ledger_row) in [
            ("", vec!["--max-duration=5"], false),
            (PRICED, vec!["--max-duration=5", "--max-cost=1"], true),
        ] {
            let provider = RawProvider::start(Mode::Hold);
            let fx = fixture("ollama", &provider.url(), extra);
            let output = run_owned(ask_cmd(&fx, &flags), Duration::from_secs(60)).await;
            assert_exit(&output, 1);
            let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(doc["limit_reason"], "max_duration", "{doc}");
            let sid = doc["session_id"].as_str().unwrap().to_owned();
            let bundle = bound(&fx, &sid, &[]).await;
            assert_eq!(outcomes(&bundle), ["deadline"]);
            if ledger_row {
                // Money limit configured: the interrupted call still owes a receipt,
                // but its counters were never seen: unknown, not an observed zero.
                assert_unknown_zero(&bundle);
            } else {
                // No receipt exists: usage is absent, not zero.
                assert!(!fx.usage_path(&sid).exists());
                assert_eq!(bundle["usage"], json!([]));
            }
            assert_eq!(provider.finish(), (1, 0), "admitted exactly once");
        }
    }

    #[tokio::test]
    async fn w2_admission_denied_before_the_provider_records_no_span() {
        let ask = Scripted::ollama(PRICED_DAILY).await;
        // The child budgets the local (TZ=UTC) day. Seed a receipt inside the current
        // UTC day and one inside the next, so admission is denied on either side of a
        // midnight rollover between seeding and the child's clock read.
        let now = chrono::Utc::now();
        let next_day = now
            .date_naive()
            .succ_opt()
            .unwrap()
            .and_hms_opt(0, 0, 1)
            .unwrap()
            .and_utc();
        let prior = |ts: i64| {
            json!({
                "timestampMs": ts,
                "sessionId": "prior", "conversationId": "prior", "providerId": "router",
                "model": MODEL, "tier": "cheap_agentic", "stepKind": null,
                "escalationReason": "none", "provenance": "observed",
                "usage": {"tokensIn": 5, "tokensOut": 0, "parentCtx": 0},
            })
            .to_string()
        };
        ask.fx.seed_usage(
            "prior",
            &[
                prior(now.timestamp_millis()),
                prior(next_day.timestamp_millis()),
            ],
        );
        ask.respond(ResponseTemplate::new(200)).await;
        let output = ask.ask(&[]).await;
        assert_exit(&output, 1);
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(doc["limit_reason"], "daily_budget", "{doc}");
        assert_eq!(ask.chat_posts().await, 0, "denied before any provider POST");
        assert!(
            !ask.fx.data.join("traces").exists(),
            "a span exists for a call that was never admitted"
        );
        let sid = doc["session_id"].as_str().unwrap();
        assert!(!ask.fx.usage_path(sid).exists());
        let target = ask.fx.out("denied.json");
        let exported = run_owned(ask.fx.export_file(sid, &target), Duration::from_secs(60)).await;
        assert_exit(&exported, 1);
        assert!(text(&exported).contains(NO_RECORDS));
        assert!(!target.exists());
    }
}

// ───────────────────────── W4: OTLP/HTTP wire ─────────────────────────

#[cfg(all(feature = "otlp-http", feature = "mcp", feature = "ollama"))]
mod wire {
    use super::recorded::{Ask, ledger_row, recorded_span};
    use super::*;
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    // ── disposable PKI: one CA per test process-run, leaves per scenario ──

    struct Ca {
        params: rcgen::CertificateParams,
        key: rcgen::KeyPair,
        pem: String,
    }

    struct Identity {
        cert: Vec<u8>,
        key: Vec<u8>,
    }

    impl Ca {
        fn new() -> Self {
            let key = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params.key_usages = vec![
                rcgen::KeyUsagePurpose::KeyCertSign,
                rcgen::KeyUsagePurpose::CrlSign,
            ];
            let mut name = rcgen::DistinguishedName::new();
            name.push(rcgen::DnType::CommonName, "rustain 23-8 disposable CA");
            params.distinguished_name = name;
            let pem = params.self_signed(&key).unwrap().pem();
            Self { params, key, pem }
        }

        fn issue(&self, san: &str) -> Identity {
            let issuer = rcgen::Issuer::from_params(&self.params, &self.key);
            let key = rcgen::KeyPair::generate().unwrap();
            let leaf = rcgen::CertificateParams::new(vec![san.to_owned()])
                .unwrap()
                .signed_by(&key, &issuer)
                .unwrap();
            Identity {
                cert: leaf.der().to_vec(),
                key: key.serialize_der(),
            }
        }
    }

    // ── scripted HTTPS collector ──

    #[derive(Clone)]
    struct Reply {
        status: u16,
        content_type: Option<&'static str>,
        location: Option<String>,
        body: Vec<u8>,
    }

    fn json_reply(body: &str) -> Reply {
        Reply {
            status: 200,
            content_type: Some("application/json"),
            location: None,
            body: body.as_bytes().to_vec(),
        }
    }

    struct Seen {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    struct Collector {
        port: u16,
        seen: Arc<Mutex<Vec<Seen>>>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    fn read_request(stream: &mut impl Read) -> Option<Seen> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut rows = head.split("\r\n");
        let mut request_line = rows.next()?.split(' ');
        let method = request_line.next()?.to_owned();
        let path = request_line.next()?.to_owned();
        let headers: Vec<(String, String)> = rows
            .filter_map(|row| row.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect();
        let mut body = buf[head_end + 4..].to_vec();
        let find = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        if find("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
            // decode chunk framing until the zero chunk
            let mut raw = std::mem::take(&mut body);
            let mut out = Vec::new();
            loop {
                let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") else {
                    let n = stream.read(&mut chunk).ok()?;
                    if n == 0 {
                        return None;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    continue;
                };
                let size =
                    usize::from_str_radix(String::from_utf8_lossy(&raw[..pos]).trim(), 16).ok()?;
                while raw.len() < pos + 2 + size + 2 {
                    let n = stream.read(&mut chunk).ok()?;
                    if n == 0 {
                        return None;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                out.extend_from_slice(&raw[pos + 2..pos + 2 + size]);
                raw.drain(..pos + 2 + size + 2);
                if size == 0 {
                    break;
                }
            }
            body = out;
        } else {
            let want: usize = find("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            while body.len() < want {
                let n = stream.read(&mut chunk).ok()?;
                if n == 0 {
                    return None;
                }
                body.extend_from_slice(&chunk[..n]);
            }
        }
        Some(Seen {
            method,
            path,
            headers,
            body,
        })
    }

    impl Collector {
        fn start(identity: Identity, script: Vec<Reply>) -> Self {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![rustls::pki_types::CertificateDer::from(identity.cert)],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(
                        rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key),
                    ),
                )
                .unwrap();
            let config = Arc::new(config);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let script = Arc::new(Mutex::new(VecDeque::from(script)));
            let thread = {
                let (seen, stop) = (seen.clone(), stop.clone());
                std::thread::spawn(move || {
                    for conn in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let Ok(tcp) = conn else { continue };
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
                        let Ok(session) = rustls::ServerConnection::new(config.clone()) else {
                            continue;
                        };
                        let mut stream = rustls::StreamOwned::new(session, tcp);
                        let Some(request) = read_request(&mut stream) else {
                            continue;
                        };
                        seen.lock().unwrap().push(request);
                        let reply = script.lock().unwrap().pop_front().unwrap_or(Reply {
                            status: 500,
                            content_type: None,
                            location: None,
                            body: Vec::new(),
                        });
                        if reply.status == 0 {
                            // Hang-up: the whole request was read, no status line is
                            // ever sent and the stream is dropped without a close_notify.
                            continue;
                        }
                        let mut head =
                            format!("HTTP/1.1 {} X\r\nConnection: close\r\n", reply.status);
                        if let Some(content_type) = reply.content_type {
                            head.push_str(&format!("Content-Type: {content_type}\r\n"));
                        }
                        if let Some(location) = &reply.location {
                            head.push_str(&format!("Location: {location}\r\n"));
                        }
                        head.push_str(&format!("Content-Length: {}\r\n\r\n", reply.body.len()));
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&reply.body);
                        let _ = stream.flush();
                        stream.conn.send_close_notify();
                        let _ = stream.flush();
                    }
                })
            };
            Self {
                port,
                seen,
                stop,
                thread: Some(thread),
            }
        }

        fn endpoint(&self) -> String {
            format!("https://127.0.0.1:{}", self.port)
        }

        fn seen(&self) -> std::sync::MutexGuard<'_, Vec<Seen>> {
            self.seen.lock().unwrap()
        }
    }

    impl Drop for Collector {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    // ── helpers ──

    fn export_cmd(
        fx: &Fx,
        session: &str,
        endpoint: &str,
        trust: Option<&Ca>,
        proxy_port: u16,
    ) -> Command {
        let mut cmd = fx.cmd();
        cmd.args([
            "export",
            "--session-id",
            session,
            "--otlp-endpoint",
            endpoint,
        ]);
        cmd.env_remove("SSL_CERT_DIR");
        match trust {
            Some(ca) => {
                let pem = fx.private.path().join("ca.pem");
                fs::write(&pem, &ca.pem).unwrap();
                cmd.env("SSL_CERT_FILE", pem);
            }
            None => {
                cmd.env_remove("SSL_CERT_FILE");
            }
        }
        point_proxies_at(&mut cmd, proxy_port);
        cmd
    }

    fn fixture_request(path: &str) -> Value {
        read_json(Path::new(path))["request"].clone()
    }

    fn sort_attributes(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    sort_attributes(child);
                    if key == "attributes" {
                        if let Some(list) = child.as_array_mut() {
                            list.sort_by_key(|item| item["key"].as_str().unwrap_or("").to_owned());
                        }
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(sort_attributes),
            _ => {}
        }
    }

    fn shape(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(shape).collect()),
            Value::String(_) => json!("string"),
            Value::Number(n) => json!(if n.is_f64() { "float" } else { "integer" }),
            Value::Bool(_) => json!("bool"),
            Value::Null => json!("null"),
        }
    }

    fn body_json(seen: &Seen) -> Value {
        serde_json::from_slice(&seen.body).expect("OTLP JSON body")
    }

    /// One flagged real run and the exporter's disposable trust.
    async fn recorded() -> (Ask, String, Ca) {
        let ask = Ask::new().await;
        let (doc, _) = ask.ask(true).await;
        let sid = doc["session_id"].as_str().unwrap().to_owned();
        (ask, sid, Ca::new())
    }

    // ── tests ──

    #[tokio::test]
    async fn export_posts_logs_then_traces_matching_the_reference_shapes() {
        let (ask, sid, ca) = recorded().await;
        let (_, span) = recorded_span(&ask.fx, &sid);
        let row = ledger_row(&ask.fx, &sid);
        let collector = Collector::start(
            ca.issue("127.0.0.1"),
            vec![
                json_reply("{\"partialSuccess\":{}}"),
                json_reply("{\"partialSuccess\":{}}"),
            ],
        );
        let (idle, idle_port) = idle_listener();
        let before = ask.fx.data_snapshot();
        let output = run(export_cmd(
            &ask.fx,
            &sid,
            &collector.endpoint(),
            Some(&ca),
            idle_port,
        ))
        .await;
        assert_exit_in(&output, 0, &ask.fx);
        assert!(output.stderr.is_empty(), "{}", text(&output));
        assert_idle(&idle);
        assert_eq!(before, ask.fx.data_snapshot(), "sources untouched");
        ask.sinks_are_free_of_run_identity(&sid, &text(&output));

        let seen = collector.seen();
        assert_eq!(seen.len(), 2, "one POST per nonempty signal");
        assert_eq!(
            (seen[0].method.as_str(), seen[0].path.as_str()),
            ("POST", "/v1/logs")
        );
        assert_eq!(
            (seen[1].method.as_str(), seen[1].path.as_str()),
            ("POST", "/v1/traces")
        );
        for request in seen.iter() {
            assert_eq!(request.header("content-type"), Some("application/json"));
            for forbidden in ["authorization", "cookie", "proxy-authorization"] {
                assert!(request.header(forbidden).is_none(), "{forbidden}");
            }
            assert!(request.header("content-encoding").is_none());
            let body = String::from_utf8_lossy(&request.body).into_owned();
            ask.sinks_are_free_of_run_identity(&sid, &body.replace("127.0.0.1", ""));
        }

        // logs: reference shape, then exact values
        let (mut logs, mut logs_ref) = (body_json(&seen[0]), fixture_request(USAGE_OK));
        sort_attributes(&mut logs);
        sort_attributes(&mut logs_ref);
        assert_eq!(shape(&logs), shape(&logs_ref));
        let log = &logs["resourceLogs"][0]["scopeLogs"][0];
        assert_eq!(log["scope"], json!({"name": "rustain.export"}));
        let record = &log["logRecords"][0];
        let ts = row["timestampMs"].as_i64().unwrap() * 1_000_000;
        assert_eq!(record["timeUnixNano"], ts.to_string());
        assert_eq!(record["body"], json!({"stringValue": "rustain.usage"}));
        assert_eq!(
            record["attributes"],
            json!([
                {"key": "provenance", "value": {"stringValue": "observed"}},
                {"key": "tokensIn", "value": {"intValue": "7"}},
                {"key": "tokensOut", "value": {"intValue": "2"}},
            ])
        );
        assert!(record.get("traceId").is_none() && record.get("spanId").is_none());

        // traces: reference shape, then the real recorded span, copied
        let (mut traces, mut traces_ref) = (body_json(&seen[1]), fixture_request(TRACE_OK));
        sort_attributes(&mut traces);
        sort_attributes(&mut traces_ref);
        assert_eq!(shape(&traces), shape(&traces_ref));
        assert!(traces["resourceSpans"][0].get("resource").is_none());
        let scope = &traces["resourceSpans"][0]["scopeSpans"][0];
        assert_eq!(scope["scope"], json!({"name": "rustain.export"}));
        let sent = &scope["spans"][0];
        assert_eq!(scope["spans"].as_array().unwrap().len(), 1);
        assert_eq!(sent["traceId"], span["traceId"]);
        assert_eq!(sent["spanId"], span["spanId"]);
        assert_eq!(sent["name"], span["name"]);
        assert_eq!(sent["startTimeUnixNano"], span["startUnixNano"]);
        assert_eq!(sent["endTimeUnixNano"], span["endUnixNano"]);
        assert_eq!(sent["kind"], 3);
        assert_eq!(sent["status"], json!({"code": 1}));
        assert_eq!(
            sent["attributes"],
            json!([{"key": "outcome", "value": {"stringValue": "ok"}}])
        );
        assert!(sent.get("parentSpanId").is_none() && sent.get("events").is_none());
    }

    #[tokio::test]
    async fn untrusted_or_mismatched_tls_sends_nothing_and_a_trust_free_run_fails() {
        let (ask, sid, ca) = recorded().await;
        let other_ca = Ca::new();
        let (idle, idle_port) = idle_listener();
        // wrong CA: the leaf is not signed by the CA the exporter trusts
        let wrong_ca = Collector::start(other_ca.issue("127.0.0.1"), vec![json_reply("{}")]);
        // wrong SAN: right CA, leaf for another loopback address
        let wrong_san = Collector::start(ca.issue("127.0.0.2"), vec![json_reply("{}")]);
        // right leaf, but no disposable trust at all (host store only)
        let untrusted = Collector::start(ca.issue("127.0.0.1"), vec![json_reply("{}")]);
        for (collector, trust) in [
            (&wrong_ca, Some(&ca)),
            (&wrong_san, Some(&ca)),
            (&untrusted, None),
        ] {
            let before = ask.fx.data_snapshot();
            let output = run(export_cmd(
                &ask.fx,
                &sid,
                &collector.endpoint(),
                trust,
                idle_port,
            ))
            .await;
            assert_refused(&output, 1, &[]);
            assert!(
                collector.seen().is_empty(),
                "request body crossed a failed handshake"
            );
            assert!(!ask.fx.out("anything").exists());
            assert_eq!(before, ask.fx.data_snapshot());
        }
        assert_idle(&idle);
    }

    #[tokio::test]
    async fn a_redirect_is_a_failure_and_is_never_followed() {
        let (ask, sid, ca) = recorded().await;
        let (idle, idle_port) = idle_listener();
        let target = format!("https://127.0.0.1:{idle_port}/v1/logs");
        for status in [301u16, 302, 307, 308] {
            let redirect = Reply {
                status,
                content_type: None,
                location: Some(target.clone()),
                body: Vec::new(),
            };
            let collector =
                Collector::start(ca.issue("127.0.0.1"), vec![redirect, json_reply("{}")]);
            let output = run(export_cmd(
                &ask.fx,
                &sid,
                &collector.endpoint(),
                Some(&ca),
                idle_port,
            ))
            .await;
            assert_refused(&output, 1, &[]);
            let seen = collector.seen();
            assert_eq!(seen.len(), 1, "{status}: stop after the first failure");
            assert_eq!(seen[0].path, "/v1/logs");
        }
        assert_idle(&idle);
    }

    #[tokio::test]
    async fn collector_replies_are_decoded_strictly_per_signal() {
        let (ask, sid, ca) = recorded().await;
        let (idle, idle_port) = idle_listener();
        let ok = |body: &str| json_reply(body);
        let non_json = |status: u16, content_type: Option<&'static str>| Reply {
            status,
            content_type,
            location: None,
            body: b"{\"partialSuccess\":{}}".to_vec(),
        };
        let oversize = {
            let message = "a".repeat(20 * 1024);
            json_reply(&format!(
                "{{\"partialSuccess\":{{\"errorMessage\":\"{message}\"}}}}"
            ))
        };
        // Silent success forms (logs first, then a plain success for traces).
        for body in [
            "{}",
            "{\"partialSuccess\":null}",
            "{\"partialSuccess\":{}}",
            "{\"partialSuccess\":{\"rejectedLogRecords\":null,\"errorMessage\":null}}",
            "{\"partialSuccess\":{\"rejectedLogRecords\":\"0\",\"errorMessage\":\"\"}}",
            "{\"partialSuccess\":{\"rejected_log_records\":0,\"error_message\":\"\"}}",
            "{\"partial_success\":{\"rejectedLogRecords\":0}}",
        ] {
            let collector = Collector::start(ca.issue("127.0.0.1"), vec![ok(body), ok("{}")]);
            let output = run(export_cmd(
                &ask.fx,
                &sid,
                &collector.endpoint(),
                Some(&ca),
                idle_port,
            ))
            .await;
            assert_exit_in(&output, 0, &ask.fx);
            assert!(output.stderr.is_empty(), "{body}: {}", text(&output));
            assert_eq!(collector.seen().len(), 2, "{body}");
        }
        // Zero rejected with a message: success, one fixed warning, no remote text.
        for (logs, traces) in [
            (
                "{\"partialSuccess\":{\"errorMessage\":\"S23_8_REMOTE\"}}",
                "{}",
            ),
            (
                "{}",
                "{\"partialSuccess\":{\"rejectedSpans\":0,\"errorMessage\":\"S23_8_REMOTE\"}}",
            ),
        ] {
            let collector = Collector::start(ca.issue("127.0.0.1"), vec![ok(logs), ok(traces)]);
            let output = run(export_cmd(
                &ask.fx,
                &sid,
                &collector.endpoint(),
                Some(&ca),
                idle_port,
            ))
            .await;
            assert_refused(&output, 0, &["S23_8_REMOTE"]);
            assert_eq!(
                String::from_utf8_lossy(&output.stderr).trim_end(),
                "collector returned a warning",
                "{logs} {traces}"
            );
            assert_eq!(collector.seen().len(), 2);
        }
        // Delivery failures on the first signal: traces are never sent.
        let failures: Vec<(&str, Reply)> = vec![
            (
                "rejected 1",
                ok(
                    "{\"partialSuccess\":{\"rejectedLogRecords\":\"1\",\"errorMessage\":\"S23_8_REMOTE\"}}",
                ),
            ),
            (
                "rejected number",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":3}}"),
            ),
            (
                "rejected exponent",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":1e1}}"),
            ),
            (
                "negative",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":-1}}"),
            ),
            (
                "fraction",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":0.5}}"),
            ),
            (
                "quoted fraction",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":\"0.5\"}}"),
            ),
            (
                "int64 overflow",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":9223372036854775808}}"),
            ),
            (
                "quoted overflow",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":\"9223372036854775808\"}}"),
            ),
            (
                "garbage count",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":\"S23_8_REMOTE\"}}"),
            ),
            (
                "bool count",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":true}}"),
            ),
            (
                "wrong signal field",
                ok("{\"partialSuccess\":{\"rejectedSpans\":0}}"),
            ),
            (
                "unknown partial field",
                ok("{\"partialSuccess\":{\"S23_8_REMOTE\":0}}"),
            ),
            ("unknown top field", ok("{\"S23_8_REMOTE\":{}}")),
            (
                "duplicate via alias",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":0,\"rejected_log_records\":0}}"),
            ),
            (
                "duplicate key",
                ok("{\"partialSuccess\":{},\"partialSuccess\":{}}"),
            ),
            (
                "duplicate top alias",
                ok("{\"partialSuccess\":{},\"partial_success\":{}}"),
            ),
            (
                "message not a string",
                ok("{\"partialSuccess\":{\"errorMessage\":5}}"),
            ),
            ("array body", ok("[]")),
            ("partialSuccess array", ok("{\"partialSuccess\":[]}")),
            (
                "nested rejected-count array",
                ok("{\"partialSuccess\":{\"rejectedLogRecords\":[0]}}"),
            ),
            ("null body", ok("null")),
            ("empty body", ok("")),
            ("truncated body", ok("{\"partialSuccess\":")),
            ("two objects", ok("{}{}")),
            ("oversize body", oversize.clone()),
            (
                "non-200",
                Reply {
                    status: 500,
                    ..ok("{}")
                },
            ),
            (
                "accepted 202",
                Reply {
                    status: 202,
                    ..ok("{}")
                },
            ),
            (
                "204",
                Reply {
                    status: 204,
                    content_type: None,
                    location: None,
                    body: Vec::new(),
                },
            ),
            ("text/plain", non_json(200, Some("text/plain"))),
            ("protobuf", non_json(200, Some("application/x-protobuf"))),
            ("no content type", non_json(200, None)),
        ];
        for (name, reply) in failures {
            let collector = Collector::start(ca.issue("127.0.0.1"), vec![reply, ok("{}")]);
            let output = run(export_cmd(
                &ask.fx,
                &sid,
                &collector.endpoint(),
                Some(&ca),
                idle_port,
            ))
            .await;
            assert_refused(&output, 1, &["S23_8_REMOTE"]);
            assert_eq!(
                collector.seen().len(),
                1,
                "{name}: no retry, no second signal"
            );
        }
        assert_idle(&idle);
    }

    #[tokio::test]
    async fn a_second_signal_failure_is_reported_after_the_first_was_delivered() {
        let (ask, sid, ca) = recorded().await;
        let (idle, idle_port) = idle_listener();
        let ok = || json_reply("{\"partialSuccess\":{}}");
        let failures = [
            (
                Reply {
                    status: 500,
                    ..ok()
                },
                "collector did not acknowledge the request",
            ),
            (
                json_reply("{\"partialSuccess\":{\"rejectedSpans\":\"1\"}}"),
                "collector rejected records",
            ),
            (
                json_reply("{\"partialSuccess\":{\"rejectedLogRecords\":0}}"),
                "outcome unknown, delivery may have happened",
            ),
            (
                json_reply("[]"),
                "outcome unknown, delivery may have happened",
            ),
            (
                json_reply("{\"partialSuccess\":{\"rejectedSpans\":[1]}}"),
                "outcome unknown, delivery may have happened",
            ),
            (
                Reply {
                    status: 307,
                    content_type: None,
                    location: Some(format!("https://127.0.0.1:{idle_port}/v1/traces")),
                    body: Vec::new(),
                },
                "collector did not acknowledge the request",
            ),
        ];
        for (reply, reason) in failures {
            let collector = Collector::start(ca.issue("127.0.0.1"), vec![ok(), reply]);
            let before = ask.fx.data_snapshot();
            let output = run(export_cmd(
                &ask.fx,
                &sid,
                &collector.endpoint(),
                Some(&ca),
                idle_port,
            ))
            .await;
            assert_refused(&output, 1, &[]);
            let said = text(&output);
            assert!(
                said.contains("failed for traces") && said.contains(reason),
                "latter signal outcome: {said}"
            );
            assert!(
                said.contains("logs were acknowledged earlier")
                    && !said.contains("no signal was acknowledged"),
                "first signal acknowledged: {said}"
            );
            let seen = collector.seen();
            assert_eq!(
                seen.len(),
                2,
                "logs delivered, traces attempted once, no rollback"
            );
            assert_eq!(seen[0].path, "/v1/logs");
            assert_eq!(seen[1].path, "/v1/traces");
            assert_eq!(before, ask.fx.data_snapshot(), "failure changed a source");
        }
        assert_idle(&idle);
    }

    #[tokio::test]
    async fn a_second_signal_hang_up_is_unknown_after_logs_and_is_not_retried() {
        let (ask, sid, ca) = recorded().await;
        let (idle, idle_port) = idle_listener();
        // status 0 is the fixture's hang-up: read the request, send nothing, close.
        let hang_up = Reply {
            status: 0,
            content_type: None,
            location: None,
            body: Vec::new(),
        };
        let collector = Collector::start(
            ca.issue("127.0.0.1"),
            vec![json_reply("{\"partialSuccess\":{}}"), hang_up],
        );
        let before = ask.fx.data_snapshot();
        let output = run(export_cmd(
            &ask.fx,
            &sid,
            &collector.endpoint(),
            Some(&ca),
            idle_port,
        ))
        .await;
        assert_refused(&output, 1, &[]);
        let said = text(&output);
        assert!(
            said.contains("failed for traces")
                && said.contains("outcome unknown, delivery may have happened")
                && said.contains("logs were acknowledged earlier")
                && !said.contains("no signal was acknowledged")
                && !said.contains("request not delivered"),
            "hang-up after the traces request: {said}"
        );
        let seen = collector.seen();
        assert_eq!(seen.len(), 2, "one logs and one traces request, no retry");
        assert_eq!(seen[0].path, "/v1/logs");
        assert_eq!(seen[1].path, "/v1/traces");
        assert_eq!(before, ask.fx.data_snapshot(), "failure changed a source");
        assert_idle(&idle);
    }
}
