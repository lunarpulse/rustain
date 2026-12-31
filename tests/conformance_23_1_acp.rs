//! Story 23.1 review round 1, ACP: a `[sandbox]` refusal reaches the client
//! (CR231-07), and a terminal interrupt stops the MCP servers' process groups
//! (CR231-03).

use std::sync::Arc;

use rustain::domain::models::AppConfig;
use rustain::infrastructure::sandbox::{HostPaths, LandlockProbe, SandboxProbe};

/// CR231-07: with `adapter = "landlock"` and no usable Landlock, `session/new`
/// fails with the shared refusal text in the protocol error's data.
#[test]
fn cr231_07_acp_session_refusal_carries_the_sandbox_notice() {
    let workspace = tempfile::tempdir().unwrap();
    let mut config = AppConfig::default();
    config.sandbox.adapter = "landlock".into();
    let probe = SandboxProbe {
        landlock: LandlockProbe::Unavailable {
            reason: "Landlock is disabled at boot".into(),
        },
        host: HostPaths::default(),
        inject_not_enforced: false,
        macos: Default::default(),
    };
    let factory = rustain::adapters::acp::run::acp_core_factory(
        config,
        Arc::new(rustain::adapters::noop::NoOpPersona),
        Some(probe),
    );
    let error = match factory(workspace.path(), &[]) {
        Ok(_) => panic!("a required sandbox that is unavailable must refuse the session"),
        Err(error) => error,
    };
    let error = serde_json::to_value(&error).unwrap();
    let notice = error["data"]["sandbox"]
        .as_str()
        .unwrap_or_else(|| panic!("the refusal text travels in the error data: {error}"));
    assert!(
        notice.starts_with(
            "[sandbox].adapter = \"landlock\" requires Landlock, but Landlock is disabled at boot."
        ),
        "{notice}"
    );
}

/// Subprocess harness for `rustain acp` interrupt tests: MCP stdio servers
/// that start a background `sleep` (outside the server's own pid) and report
/// receipt of tools/list (`FAKE_MCP_LISTED_FILE`), never a fixed sleep.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
mod interrupt {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
    use tokio::process::{Child, ChildStdin, ChildStdout};

    pub fn gone(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit(')')
                .next()
                .is_some_and(|rest| rest.trim_start().starts_with('Z')),
        }
    }

    pub struct Acp {
        pub child: Child,
        pub stdin: ChildStdin,
        pub lines: Lines<BufReader<ChildStdout>>,
        pub workspace: tempfile::TempDir,
        data: tempfile::TempDir,
        _config: tempfile::TempDir,
    }

    impl Acp {
        pub async fn spawn(workspace: tempfile::TempDir) -> Self {
            // Landlock includes the temporary root; keep trusted session storage outside it.
            let data = tempfile::tempdir_in(env!("HOME")).unwrap();
            let config = tempfile::tempdir_in(env!("HOME")).unwrap();
            let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
                .arg("acp")
                .current_dir(workspace.path())
                .env("RUSTAIN_DATA_DIR", data.path())
                .env("RUSTAIN_CONFIG_DIR", {
                    // An explicitly named config directory must exist and hold a config.toml.
                    let __dir = config.path();
                    std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                    if !__dir.join("config.toml").exists() {
                        std::fs::write(__dir.join("config.toml"), "").unwrap();
                    }
                    __dir
                })
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("OPENAI_API_KEY")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn `rustain acp`");
            let stdin = child.stdin.take().unwrap();
            let lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut acp = Self {
                child,
                stdin,
                lines,
                workspace,
                data,
                _config: config,
            };
            acp.send(serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": 1, "clientCapabilities": {} }
            }))
            .await;
            acp.response(1).await;
            acp
        }

        pub async fn send(&mut self, body: serde_json::Value) {
            self.stdin
                .write_all(format!("{body}\n").as_bytes())
                .await
                .unwrap();
            self.stdin.flush().await.unwrap();
        }

        pub async fn response(&mut self, id: u64) -> serde_json::Value {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                assert!(Instant::now() < deadline, "no response to request {id}");
                if let Ok(Ok(Some(raw))) =
                    tokio::time::timeout(Duration::from_millis(200), self.lines.next_line()).await
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
                    && value["id"] == id
                {
                    return value;
                }
            }
        }

        /// An MCP server spec whose wrapper starts a background `sleep`,
        /// records its pid in `name.pid` and signals `name.listed` when the
        /// server receives tools/list (before the client installs the result).
        pub fn server(&self, name: &str) -> (serde_json::Value, PathBuf, PathBuf, PathBuf) {
            let pid = self.workspace.path().join(format!("{name}.pid"));
            let leader = self.workspace.path().join(format!("{name}.leader"));
            let listed = self.workspace.path().join(format!("{name}.listed"));
            let script = format!(
                "echo $$ > '{}'; sleep 300 & echo $! > '{}'; exec \"$FAKE_MCP\"",
                leader.display(),
                pid.display()
            );
            let spec = serde_json::json!({
                "name": name,
                "command": "sh",
                "args": ["-c", script],
                "env": [
                    { "name": "FAKE_MCP", "value": env!("CARGO_BIN_EXE_fake-mcp-server") },
                    { "name": "FAKE_MCP_IGNORE_STDIN_EOF", "value": "1" },
                    { "name": "FAKE_MCP_LISTED_FILE", "value": listed.display().to_string() }
                ]
            });
            (spec, pid, leader, listed)
        }

        pub fn pid(&self) -> i32 {
            self.child.id().expect("pid") as i32
        }
    }

    /// Wait for `path` (written by a fixture process), then its pid content.
    pub async fn ready(path: &Path, what: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && !text.trim().is_empty()
            {
                return text;
            }
            assert!(Instant::now() < deadline, "{what} never happened");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn process_ids(descendant: &Path, leader: &Path) -> [i32; 2] {
        [
            ready(descendant, "the MCP descendant")
                .await
                .trim()
                .parse()
                .unwrap(),
            ready(leader, "the MCP leader")
                .await
                .trim()
                .parse()
                .unwrap(),
        ]
    }

    /// Activate the real store and save through the public storage port.
    pub async fn seed_session(acp: &Acp, cwd: &Path, id: &str) {
        use rustain::domain::ports::StoragePort as _;

        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
            .args([
                "--sandbox-adapter",
                "noop",
                "session",
                "upgrade-store",
                "--ack-offline",
            ])
            .current_dir(cwd)
            .env("RUSTAIN_DATA_DIR", acp.data.path())
            .env("RUSTAIN_CONFIG_DIR", {
                // An explicitly named config directory must exist and hold a config.toml.
                let __dir = acp._config.path();
                std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
                if !__dir.join("config.toml").exists() {
                    std::fs::write(__dir.join("config.toml"), "").unwrap();
                }
                __dir
            })
            .output()
            .await
            .expect("run session upgrade-store");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let active = stdout
            .trim()
            .strip_prefix("Session store active at ")
            .unwrap();
        let storage = rustain::adapters::filesystem::FileSystemStorage::with_workspace_root(
            PathBuf::from(active),
            cwd.to_path_buf(),
        );
        storage
            .save_conversation(&rustain::domain::models::Conversation {
                id: id.into(),
                title: "saved session".into(),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    /// Stop through EOF or a signal and assert every fixture process is gone.
    pub async fn stop(acp: Acp, processes: &[i32], signal: Option<i32>) {
        stop_expected(acp, processes, signal, &[signal.map_or(0, |s| 128 + s)]).await;
    }

    pub async fn stop_expected(
        mut acp: Acp,
        processes: &[i32],
        signal: Option<i32>,
        expected: &[i32],
    ) {
        for pid in processes {
            assert!(
                !gone(*pid),
                "control: MCP process {pid} runs before shutdown"
            );
        }
        if let Some(signal) = signal {
            // SAFETY: signalling our own child process.
            assert_eq!(unsafe { libc::kill(acp.pid(), signal) }, 0);
        } else {
            // ChildStdin::shutdown is a no-op for Unix pipes; close the
            // descriptor itself so the ACP process actually observes EOF.
            drop(acp.stdin);
        }
        let exited = tokio::time::timeout(Duration::from_secs(15), acp.child.wait()).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        for pid in processes {
            while !gone(*pid) {
                if Instant::now() >= deadline {
                    // SAFETY: cleaning up the leaked fixture process.
                    unsafe { libc::kill(*pid, libc::SIGKILL) };
                    panic!("the MCP server's descendant {pid} outlived `rustain acp`");
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let status = exited
            .expect("rustain acp exits after shutdown")
            .expect("wait status");
        assert!(
            status.code().is_some_and(|code| expected.contains(&code)),
            "{status:?}, expected one of {expected:?}"
        );
    }

    pub async fn interrupt(acp: Acp, processes: &[i32]) {
        stop(acp, processes, Some(libc::SIGINT)).await;
    }

    /// Fill the actual stdout pipe with ordinary responses without consuming
    /// them. Each bounded request is sent only when stdin is writable.
    pub async fn fill_stdout(acp: &mut Acp) {
        use std::os::fd::AsRawFd;
        acp.send(serde_json::json!({
            "jsonrpc": "2.0", "id": 10, "method": "initialize",
            "params": { "protocolVersion": 1, "clientCapabilities": {} }
        }))
        .await;
        let response = acp.response(10).await;
        assert!(response.get("result").is_some(), "{response}");
        let response_bytes = serde_json::to_vec(&response).unwrap().len() as i32 + 1;
        let fd = acp.lines.get_ref().get_ref().as_raw_fd();
        // SAFETY: fd is the live read end of this test's stdout pipe.
        let capacity = unsafe { libc::fcntl(fd, libc::F_SETPIPE_SZ, 4096) };
        assert!(capacity > 0);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut id = 11_u64;
        loop {
            let mut available: libc::c_int = 0;
            // SAFETY: FIONREAD writes an integer to the supplied live pointer.
            assert_eq!(
                unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) },
                0
            );
            if available > 0 && available > capacity - response_bytes {
                // The pipe has less room than one response, but the server may
                // already have answered every request written so far, leaving
                // nothing blocked on stdout. Send one more request: its
                // response cannot fit, so the server is deterministically
                // wedged on the full pipe when the caller closes stdin.
                let request = format!(
                    "{}\n",
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": id, "method": "initialize",
                        "params": { "protocolVersion": 1, "clientCapabilities": {} }
                    })
                );
                // A server that is wedged already has stopped reading: with stdin full too,
                // the request cannot be written and is not needed.
                if let Ok(written) = tokio::time::timeout(
                    Duration::from_millis(500),
                    acp.stdin.write_all(request.as_bytes()),
                )
                .await
                {
                    written.unwrap();
                }
                return;
            }
            assert!(Instant::now() < deadline, "stdout pipe never filled");
            let request = format!(
                "{}\n",
                serde_json::json!({
                    "jsonrpc": "2.0", "id": id, "method": "initialize",
                    "params": { "protocolVersion": 1, "clientCapabilities": {} }
                })
            );
            tokio::select! {
                written = acp.stdin.write(request.as_bytes()) => {
                    assert_eq!(written.unwrap(), request.len());
                    id += 1;
                }
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    }
}

/// CR231-03: SIGINT to `rustain acp` stops a settled session's MCP server
/// process group; the server's background descendant (and the server, which
/// ignores stdin EOF) do not outlive rustain.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn cr231_03_sigint_stops_the_mcp_process_groups() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let (server, pid, leader, listed) = acp.server("group");
    let cwd = acp.workspace.path().to_path_buf();
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    assert!(
        acp.response(2).await.get("result").is_some(),
        "session/new answered"
    );
    ready(&listed, "the MCP handshake").await;
    let processes = process_ids(&pid, &leader).await;
    interrupt(acp, &processes).await;
}

/// A failed load never starts its MCP server, and ACP remains usable.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r2_03_a_failed_session_load_leaves_no_mcp_server_behind() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let (server, pid, leader, listed) = acp.server("failed");
    let cwd = acp.workspace.path().to_path_buf();
    seed_session(&acp, &cwd, "existing").await;
    // A missing durable conversation must fail before provider startup.
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/load",
        "params": { "sessionId": "acp-unknown", "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), acp.response(2))
        .await
        .expect("failed load responds promptly");
    assert!(response.get("error").is_some(), "{response}");
    assert!(!leader.exists(), "failed load started the MCP leader");
    assert!(!pid.exists(), "failed load started an MCP descendant");
    assert!(!listed.exists(), "failed load reached tools/list");
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [] }
    }))
    .await;
    assert!(acp.response(3).await.get("result").is_some());
    assert!(acp.child.try_wait().unwrap().is_none(), "ACP remains alive");
    stop(acp, &[], None).await;
}

/// Bounded ordinary protocol responses fill stdout; a stop must still reap
/// the settled session's MCP process group.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r2_04_load_with_full_stdout_is_still_interrupted() {
    use interrupt::*;

    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let (server, pid, leader, listed) = acp.server("blocked-output");
    let cwd = acp.workspace.path().to_path_buf();
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    assert!(acp.response(2).await.get("result").is_some());
    ready(&listed, "the MCP handshake").await;
    let processes = process_ids(&pid, &leader).await;

    fill_stdout(&mut acp).await;
    interrupt(acp, &processes).await;
}

/// A client may half-close stdin while leaving a full stdout pipe open.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r3_01_eof_with_full_stdout_stops_owned_mcp() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let (server, pid, leader, listed) = acp.server("eof-blocked-output");
    let cwd = acp.workspace.path().to_path_buf();
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    assert!(acp.response(2).await.get("result").is_some());
    ready(&listed, "the MCP handshake").await;
    let processes = process_ids(&pid, &leader).await;
    fill_stdout(&mut acp).await;
    // 1 when a response was still blocked on stdout, 0 when the SDK dropped it at EOF.
    stop_expected(acp, &processes, None, &[0, 1]).await;
}

/// A full node tree rejects a new session before its MCP process starts.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r3_05_full_tree_rejects_before_mcp_startup() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let cwd = acp.workspace.path().to_path_buf();
    for id in 2..2 + rustain::infrastructure::subagent::node_tree::MAX_CHILDREN as u64 {
        acp.send(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "session/new",
            "params": { "cwd": cwd, "mcpServers": [] }
        }))
        .await;
        assert!(acp.response(id).await.get("result").is_some());
    }
    let (server, pid, leader, _) = acp.server("not-admitted");
    let id = 100;
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": id, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    assert!(acp.response(id).await.get("error").is_some());
    assert!(
        !pid.exists() && !leader.exists(),
        "rejected session started MCP"
    );
    stop(acp, &[], None).await;
}

/// A failed restore of a live id must not evict its existing session.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r3_05_failed_restore_keeps_live_session() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let cwd = acp.workspace.path().to_path_buf();
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [] }
    }))
    .await;
    let response = acp.response(2).await;
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/load",
        "params": { "sessionId": session, "cwd": cwd, "mcpServers": [] }
    }))
    .await;
    assert!(acp.response(3).await.get("error").is_some());
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/close",
        "params": { "sessionId": session }
    }))
    .await;
    assert!(acp.response(4).await.get("result").is_some());
    stop(acp, &[], None).await;
}

/// Failed admissions release their slots before later requests.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r3_05_failed_loads_release_admission() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let cwd = acp.workspace.path().to_path_buf();
    for id in 2..14 {
        acp.send(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "session/load",
            "params": { "sessionId": format!("acp-missing-{id}"), "cwd": cwd, "mcpServers": [] }
        }))
        .await;
        assert!(acp.response(id).await.get("error").is_some());
    }
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 20, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [] }
    }))
    .await;
    assert!(acp.response(20).await.get("result").is_some());
    stop(acp, &[], None).await;
}

/// EOF takes the same complete teardown path as a terminal stop.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r2_03_eof_stops_settled_mcp_process_groups() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let (server, pid, leader, listed) = acp.server("eof");
    let cwd = acp.workspace.path().to_path_buf();
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    assert!(acp.response(2).await.get("result").is_some());
    ready(&listed, "the MCP handshake").await;
    let processes = process_ids(&pid, &leader).await;
    stop(acp, &processes, None).await;
}

/// SIGTERM uses its own conventional 128 + signal status after cleanup.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r2_03_sigterm_stops_settled_mcp_process_groups() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let (server, pid, leader, listed) = acp.server("term");
    let cwd = acp.workspace.path().to_path_buf();
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": { "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    assert!(acp.response(2).await.get("result").is_some());
    ready(&listed, "the MCP handshake").await;
    let processes = process_ids(&pid, &leader).await;
    stop(acp, &processes, Some(libc::SIGTERM)).await;
}

/// A committed load with a stalled MCP handshake is interrupted.
#[cfg(all(target_os = "linux", feature = "test-fake-mcp"))]
#[tokio::test]
async fn r2_03_in_flight_load_stops_mid_handshake_mcp_process_group() {
    use interrupt::*;
    let mut acp = Acp::spawn(tempfile::tempdir().unwrap()).await;
    let (mut server, pid, leader, _) = acp.server("mid-handshake");
    let entered = acp.workspace.path().join("mid-handshake.entered");
    let env = server["env"].as_array_mut().unwrap();
    env.push(serde_json::json!({"name": "FAKE_MCP_HANG_TOOLS_LIST", "value": "1"}));
    env.push(serde_json::json!({
        "name": "FAKE_MCP_LIST_ENTERED_FILE", "value": entered.display().to_string()
    }));
    let cwd = acp.workspace.path().join("loaded-workspace");
    std::fs::create_dir(&cwd).unwrap();
    seed_session(&acp, &cwd, "saved").await;
    acp.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/load",
        "params": { "sessionId": "acp-saved", "cwd": cwd, "mcpServers": [server] }
    }))
    .await;
    let response = acp.response(2).await;
    assert!(response.get("result").is_some(), "{response}");
    ready(&entered, "MCP tools/list entry").await;
    let processes = process_ids(&pid, &leader).await;
    interrupt(acp, &processes).await;
}
