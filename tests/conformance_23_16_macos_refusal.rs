//! Story 23.16 keystones (AC5, AC6): on a macOS host that cannot enforce the sandbox, a tool
//! command never starts, and YOLO is refused before any provider request.
//!
//! The macOS probe is injected (`LandlockProbe::NotSupported { os: "macos" }` plus a
//! `MacosProbe`), so this runs on every unix host. Bash goes through the tools port of the
//! production `ask` composition (`build_cli_core_with_sandbox`), not through the manager
//! alone. The MCP stdio half lives in `conformance_23_1_mcp_sandbox.rs`.
#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;

use rustain::domain::models::AppConfig;
use rustain::domain::ports::ToolSetPort;
use rustain::infrastructure::composition::build_cli_core_with_sandbox;
use rustain::infrastructure::sandbox::{HostPaths, LandlockProbe, MacosProbe, SandboxProbe};
use tokio_util::sync::CancellationToken;

/// Marks the re-executed child of [`isolated`].
const CHILD: &str = "RUSTAIN_TEST_23_16_CHILD";

/// Composition resolves and opens the real data root's session store. Re-run the test in a
/// child process whose data root is a private directory outside the writable set (under HOME, which the session store accepts), so the
/// operator's store is never touched and an ambient `RUSTAIN_DATA_DIR` cannot interfere.
/// Returns `true` in the child (run the body), `false` in the parent (the child ran it).
fn isolated(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let data = tempfile::Builder::new()
        .prefix("macos-refusal-data")
        .tempdir_in(env!("HOME"))
        .expect("private data root");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("RUSTAIN_DATA_DIR", data.path())
        .output()
        .expect("re-run the test in a child process");
    assert!(
        output.status.success(),
        "{test} failed in its isolated child:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

fn macos_probe(data: &Path, macos: MacosProbe) -> SandboxProbe {
    let mut host = HostPaths::detect();
    host.credential_files = HostPaths::credential_paths(data);
    SandboxProbe {
        landlock: LandlockProbe::NotSupported { os: "macos".into() },
        host,
        inject_not_enforced: false,
        macos,
    }
}

fn tools(workspace: &Path, data: &Path, macos: MacosProbe) -> Arc<dyn ToolSetPort> {
    let (core, _session) = build_cli_core_with_sandbox(
        &AppConfig::default(),
        workspace,
        false,
        Arc::new(rustain::adapters::noop::NoOpPersona),
        &macos_probe(data, macos),
    )
    .expect("the headless core composes");
    core.tools
}

async fn bash(tools: &Arc<dyn ToolSetPort>, command: &str) -> (bool, String) {
    match tools
        .execute(
            "Bash",
            serde_json::json!({ "command": command }),
            CancellationToken::new(),
        )
        .await
    {
        Ok(result) => (!result.is_error, result.content),
        Err(error) => (false, error.to_string()),
    }
}

fn refusal() -> MacosProbe {
    MacosProbe::Unavailable {
        reason: "no sandbox mechanism in this build".into(),
    }
}

/// AC5: the refused status never spawns; the dormant `NoOpSandbox` creates the marker.
#[tokio::test]
async fn a_refused_status_never_spawns_the_bash_command() {
    if !isolated("conformance_23_16_macos_refusal::a_refused_status_never_spawns_the_bash_command")
    {
        return;
    }
    let ws = tempfile::tempdir().unwrap();
    let data = std::path::PathBuf::from(std::env::var_os("RUSTAIN_DATA_DIR").unwrap());
    let command = |marker: &Path| format!("touch '{}'", marker.display());

    // Positive control: the dormant macOS state is today's NoOp and the command runs.
    let control_marker = ws.path().join("control-marker");
    let control = tools(ws.path(), &data, MacosProbe::NotSupported);
    let (ok, msg) = bash(&control, &command(&control_marker)).await;
    assert!(ok, "the control command runs: {msg}");
    assert!(control_marker.exists(), "NoOpSandbox creates the marker");

    for probe in [
        refusal(),
        MacosProbe::SelfCheckFailed {
            reason: "canary write escaped".into(),
        },
    ] {
        let marker = ws.path().join("refused-marker");
        let refused = tools(ws.path(), &data, probe);
        let (ok, msg) = bash(&refused, &command(&marker)).await;
        assert!(!ok, "the command must be refused: {msg}");
        assert!(msg.contains("sandbox"), "a visible refusal: {msg}");
        // No process started: give a wrongly started one time to run before looking.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!marker.exists(), "the refused command must not start");
    }
}

/// AC6: `ask --yolo` composes the core before any provider request; a refusal status
/// refuses it with the notice, the dormant state permits it.
#[test]
fn yolo_is_refused_under_the_macos_refusal_status() {
    if !isolated("conformance_23_16_macos_refusal::yolo_is_refused_under_the_macos_refusal_status")
    {
        return;
    }
    let ws = tempfile::tempdir().unwrap();
    let data = std::path::PathBuf::from(std::env::var_os("RUSTAIN_DATA_DIR").unwrap());
    for macos in [
        refusal(),
        MacosProbe::SelfCheckFailed {
            reason: "canary".into(),
        },
    ] {
        let refused = build_cli_core_with_sandbox(
            &AppConfig::default(),
            ws.path(),
            true,
            Arc::new(rustain::adapters::noop::NoOpPersona),
            &macos_probe(&data, macos),
        );
        let message = match refused {
            Ok(_) => panic!("YOLO must be refused"),
            Err(error) => error.to_string(),
        };
        assert!(
            message.contains("tool commands will not run") && message.contains("macOS"),
            "{message}"
        );
    }
    assert!(
        build_cli_core_with_sandbox(
            &AppConfig::default(),
            ws.path(),
            true,
            Arc::new(rustain::adapters::noop::NoOpPersona),
            &macos_probe(&data, MacosProbe::NotSupported),
        )
        .is_ok(),
        "the dormant state keeps YOLO permitted"
    );
}
