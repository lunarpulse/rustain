//! Story 23.12: ACP never advertises `Diagnostics`, even with a trusted registration in the
//! configuration directory. The real `rustain acp` binary (built with `lsp-diagnostics`) runs
//! `initialize`, `session/new`, `session/prompt` against a scripted 127.0.0.1 provider; the
//! provider's first request lists the tools the session offered. The foreground-TUI witnesses
//! live in `tests_tui/test_story_23_12_lsp_diagnostics_tui.py`.
//!
//! Needs Landlock ABI 6 for the control (an ACP session with its ordinary tools); skips loudly
//! otherwise (`RUSTAIN_REQUIRE_LANDLOCK=1` fails instead).

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODEL: &str = "lsp-acp-model";

#[tokio::test]
async fn acp_does_not_advertise_diagnostics_even_with_a_trusted_registration() {
    let test = "lsp_acp_not_advertised";
    if !rustain::adapters::sandbox::landlock::require_landlock(
        test,
        rustain::adapters::sandbox::landlock::SCOPE_ABI,
    ) {
        return;
    }
    // Registry and program under HOME (the target tmp chain is group writable and untrusted).
    let trusted = tempfile::tempdir_in(env!("HOME")).unwrap();
    let data = tempfile::tempdir_in(env!("HOME")).unwrap();
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let trusted_path = std::fs::canonicalize(trusted.path()).unwrap();
    let (cfg, bin) = (trusted_path.join("cfg"), trusted_path.join("bin"));
    for dir in [
        &cfg,
        &bin,
        &root.path().join("home"),
        &root.path().join("workspace"),
    ] {
        std::fs::create_dir(dir).unwrap();
    }
    let workspace = std::fs::canonicalize(root.path().join("workspace")).unwrap();
    let script = bin.join("server.sh");
    std::fs::write(&script, "#!/usr/bin/bash\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let registry = cfg.join(rustain::adapters::lsp_diagnostics::REGISTRY_FILE);
    std::fs::write(
        &registry,
        format!(
            "[[server]]\nlanguage_id = \"rust\"\nextensions = [\"rs\"]\ncommand = {:?}\n\
             args = []\nread_paths = [\"/usr\"]\n",
            script.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mock = MockServer::start().await;
    std::fs::write(
        cfg.join("config.toml"),
        format!(
            "model = {MODEL:?}\n[provider.ollama]\nprovider_id = \"ollama\"\nmodel_id = {MODEL:?}\n\
             api_key_env = \"\"\nsupports_tools = true\ndiscover_models = false\nbase_url = {:?}\n",
            mock.uri()
        ),
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [], "data": []})))
        .mount(&mock)
        .await;
    let reply = json!({
        "model": MODEL, "done": true, "done_reason": "stop",
        "message": {"role": "assistant", "content": "hello"},
        "prompt_eval_count": 10, "eval_count": 5,
    });
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(format!("{reply}\n"), "application/x-ndjson"),
        )
        .mount(&mock)
        .await;

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
        .arg("acp")
        .env_clear()
        .env("HOME", root.path().join("home"))
        .env("RUSTAIN_CONFIG_DIR", {
            // An explicitly named config directory must exist and hold a config.toml.
            let __dir = &cfg;
            std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
            if !__dir.join("config.toml").exists() {
                std::fs::write(__dir.join("config.toml"), "").unwrap();
            }
            __dir
        })
        .env("RUSTAIN_DATA_DIR", data.path())
        .env("TZ", "UTC")
        .current_dir(&workspace)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn rustain acp");
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    let mut session = String::new();
    for request in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": 1, "clientCapabilities": {}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
               "params": {"cwd": workspace, "mcpServers": []}}),
    ] {
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        let response = read_response(&mut lines, &request["id"]).await;
        if request["id"] == 2 {
            session = response["result"]["sessionId"]
                .as_str()
                .unwrap_or_else(|| panic!("session/new: {response}"))
                .to_owned();
        }
    }
    let prompt = json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "hi"}]}});
    stdin
        .write_all(format!("{prompt}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    let response = read_response(&mut lines, &json!(3)).await;

    let posts: Vec<Value> = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/chat")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let first = posts
        .first()
        .unwrap_or_else(|| panic!("the prompt never reached the provider: {response}"));
    let names: Vec<&str> = first["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        names.contains(&"Write"),
        "control: ACP must offer its ordinary tools, got {names:?}"
    );
    assert!(
        !names.contains(&"Diagnostics"),
        "ACP advertised Diagnostics: {names:?}"
    );
    let _ = child.start_kill();
    let _ = child.wait().await;
}

async fn read_response(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: &Value,
) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "no ACP response to {id}"
        );
        if let Ok(Ok(Some(raw))) =
            tokio::time::timeout(Duration::from_millis(200), lines.next_line()).await
            && let Ok(value) = serde_json::from_str::<Value>(&raw)
            && value["id"] == *id
        {
            return value;
        }
    }
}
