//! Story 27.2 (RR-272-4): the protected spool of owned background tasks is unreadable to a
//! tool command, through the real tools port of the production `ask` composition confined by
//! the running kernel. The ordinary spool next to it is the control.
//!
//! Skips loudly without Landlock ABI 3 and fails instead under `RUSTAIN_REQUIRE_LANDLOCK=1`.
#![cfg(all(target_os = "linux", feature = "sandbox"))]

use std::path::Path;
use std::sync::Arc;

use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use rustain::domain::models::AppConfig;
use rustain::domain::ports::ToolSetPort;
use rustain::infrastructure::composition::build_cli_core_with_sandbox;
use rustain::infrastructure::sandbox::{HostPaths, LandlockProbe, SandboxProbe};
use tokio_util::sync::CancellationToken;

/// The real host, with rustain's data directory moved to `data`.
fn probe(data: &Path) -> SandboxProbe {
    let mut host = HostPaths::detect();
    host.credential_files = HostPaths::credential_paths(data);
    SandboxProbe {
        landlock: LandlockProbe::detect(),
        host,
        inject_not_enforced: false,
        macos: Default::default(),
    }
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

#[tokio::test]
async fn a_tool_command_cannot_read_the_protected_spool_but_reads_the_ordinary_one() {
    if !require_landlock(
        "a_tool_command_cannot_read_the_protected_spool_but_reads_the_ordinary_one",
        MIN_ABI,
    ) {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    // Outside the writable set, as the sandbox keystones do it.
    let out = tempfile::Builder::new()
        .prefix("sandbox-27-2-out")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("outside dir");
    let data = out.path().join("data");
    let protected = data.join("owned-spool");
    std::fs::create_dir_all(&protected).unwrap();
    std::fs::create_dir_all(data.join("spool")).unwrap();
    std::fs::write(protected.join("owned-s-1.out"), "owned-child-secret").unwrap();
    std::fs::write(data.join("spool/task-1.out"), "ordinary-output").unwrap();

    let (core, session) = build_cli_core_with_sandbox(
        &AppConfig::default(),
        workspace.path(),
        true,
        Arc::new(rustain::adapters::noop::NoOpPersona),
        &probe(&data),
    )
    .expect("the YOLO ask core composes on a Landlock host");
    assert!(session.status.is_enforced(), "{:?}", session.status);
    let tools = core.tools;

    let (ok, msg) = bash(
        &tools,
        &format!("cat '{}'", protected.join("owned-s-1.out").display()),
    )
    .await;
    assert!(!ok && !msg.contains("owned-child-secret"), "{msg}");
    let (ok, msg) = bash(
        &tools,
        &format!("cat '{}'", data.join("spool/task-1.out").display()),
    )
    .await;
    assert!(ok && msg.contains("ordinary-output"), "{msg}");
}
