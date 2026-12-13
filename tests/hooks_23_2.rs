//! Stories 23.2a / 23.2b black-box witnesses: the real `rustain ask` binary, a local
//! provider fixture, the operator's per-user `hooks.toml`, the real Landlock/seccomp
//! confinement and real child processes. Nothing here is a direct runner call, a handcrafted
//! grant or a fake backend.
//!
//! Linux only (the hook confinement is Landlock ABI 6 plus seccomp); `RUSTAIN_REQUIRE_LANDLOCK=1`
//! turns an unsupported host into a failure instead of a loud skip.
#![cfg(all(target_os = "linux", feature = "sandbox"))]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "hooks-fixture-model";

fn landlock_ready(test: &str) -> bool {
    rustain::adapters::sandbox::landlock::require_landlock(test, 6)
}

/// The shell the fixtures register as a plain fixed command (`sh -c <literal script>`).
fn sh() -> String {
    fs::canonicalize("/usr/bin/sh")
        .unwrap()
        .display()
        .to_string()
}

fn ollama_reply(text: &str) -> String {
    format!(
        "{}\n",
        json!({
            "model": MODEL, "done": true, "done_reason": "stop",
            "message": {"role": "assistant", "content": text},
            "prompt_eval_count": 3, "eval_count": 2,
        })
    )
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct Ask {
    /// Workspace and application config (outside any trusted location, like a project).
    root: tempfile::TempDir,
    /// The operator's HOME: a private tree whose every ancestor is user- or root-owned.
    home: tempfile::TempDir,
    server: MockServer,
    workspace: PathBuf,
    /// The rustain executable that runs `ask`; a driver test runs the installed copy, which is
    /// also the registered driver (the registry binds the mode to the running executable).
    exe: PathBuf,
}

impl Ask {
    async fn new(replies: &[&str], extra_config: &str) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = tempfile::tempdir_in(env!("HOME")).unwrap();
        let server = MockServer::start().await;
        let workspace = root.path().join("workspace");
        for dir in [&workspace, &root.path().join("config")] {
            fs::create_dir_all(dir).unwrap();
        }
        let workspace = fs::canonicalize(workspace).unwrap();
        private_dir(&home.path().join(".config"));
        private_dir(&home.path().join(".config/rustain"));
        private_dir(&home.path().join("data"));
        let config = format!(
            "model = {MODEL:?}\n[provider.ollama]\nprovider_id = \"ollama\"\nmodel_id = {MODEL:?}\n\
             api_key_env = \"\"\nsupports_tools = true\ndiscover_models = false\n\
             base_url = {:?}\n{extra_config}",
            server.uri()
        );
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
            .mount(&server)
            .await;
        for reply in replies {
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(ollama_reply(reply), "application/x-ndjson"),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        Self {
            root,
            home,
            server,
            workspace,
            exe: PathBuf::from(env!("CARGO_BIN_EXE_rustain")),
        }
    }

    /// The one place hooks can be registered.
    fn hooks_path(&self) -> PathBuf {
        self.home.path().join(".config/rustain/hooks.toml")
    }

    fn register(&self, toml: &str) {
        let path = self.hooks_path();
        fs::write(&path, toml).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.exe);
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env("RUSTAIN_CONFIG_DIR", self.root.path().join("config"))
            .env("RUSTAIN_DATA_DIR", self.home.path().join("data"))
            .env("TZ", "UTC")
            .current_dir(&self.workspace)
            .arg("ask")
            .arg("Say the word")
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        tokio::time::timeout(Duration::from_secs(60), self.command(args).output())
            .await
            .expect("ask did not exit")
            .expect("launch ask")
    }

    async fn posts(&self) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| {
                request.method.as_str() == "POST" && request.url.path() == "/api/chat"
            })
            .count()
    }

    fn marker(&self, name: &str) -> bool {
        self.workspace.join(name).exists()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn on_stop(script: &str) -> String {
    format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", {script:?}]\nread_paths = [\"/usr\"]\n",
        sh()
    )
}

#[tokio::test]
async fn without_a_registration_nothing_runs_and_no_other_source_can_arm_a_hook() {
    if !landlock_ready("hooks_default_off") {
        return;
    }
    let ask = Ask::new(&["the word"], "").await;
    // Every place a project, a config override or a profile could plausibly name a hook.
    let decoy = on_stop("echo decoy > marker.txt");
    private_dir(&ask.workspace.join(".rustain"));
    fs::write(ask.workspace.join(".rustain/hooks.toml"), &decoy).unwrap();
    fs::write(ask.workspace.join("hooks.toml"), &decoy).unwrap();
    fs::write(ask.root.path().join("config/hooks.toml"), &decoy).unwrap();
    assert!(!ask.hooks_path().exists());

    let output = ask.run(&[]).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stdout(&output).contains("the word"));
    assert!(
        !ask.marker("marker.txt"),
        "no alternate source may arm a hook"
    );
    assert_eq!(ask.posts().await, 1);
}

#[tokio::test]
async fn a_registered_check_runs_confined_in_the_workspace_and_a_zero_exit_releases_the_end() {
    if !landlock_ready("hooks_generic_pass") {
        return;
    }
    let ask = Ask::new(&["the word"], "").await;
    ask.register(&on_stop("pwd > cwd.txt; echo ran > marker.txt"));
    let output = ask.run(&[]).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stdout(&output).contains("the word"));
    assert_eq!(
        fs::read_to_string(ask.workspace.join("marker.txt")).unwrap(),
        "ran\n"
    );
    assert_eq!(
        fs::read_to_string(ask.workspace.join("cwd.txt"))
            .unwrap()
            .trim(),
        ask.workspace.to_str().unwrap(),
        "the check's working directory is the designated workspace"
    );
    assert_eq!(ask.posts().await, 1);
}

#[tokio::test]
async fn an_unclassified_nonzero_check_is_not_success_and_is_never_repaired() {
    if !landlock_ready("hooks_generic_nonzero") {
        return;
    }
    let ask = Ask::new(&["the word", "a repaired word"], "").await;
    ask.register(&on_stop("echo 'tests are red' >&2; exit 3"));
    let output = ask.run(&[]).await;
    assert_ne!(output.status.code(), Some(0));
    let err = stderr(&output);
    assert!(err.contains("end-of-turn check did not pass"), "{err}");
    assert!(
        err.contains("status 3") && err.contains("tests are red"),
        "{err}"
    );
    assert!(err.contains("unclassified"), "{err}");
    assert_eq!(
        ask.posts().await,
        1,
        "a generic non-zero exit never repairs"
    );

    // The structured formats carry the failure too and never a successful terminal.
    let ask = Ask::new(&["the word"], "").await;
    ask.register(&on_stop("exit 3"));
    let output = ask.run(&["--output-format", "json"]).await;
    assert_ne!(output.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&output.stdout).expect("one JSON error document");
    assert!(
        doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("did not pass"),
        "{doc}"
    );
    assert!(doc["response"].is_null(), "{doc}");
}

#[tokio::test]
async fn a_check_that_cannot_be_confined_is_refused_and_never_run() {
    if !landlock_ready("hooks_unconfinable") {
        return;
    }
    // The operator's own trusted configuration turned the sandbox off: nothing can confine
    // a hook, so a registered check must not run (fail closed, no fallback).
    let ask = Ask::new(&["the word"], "[sandbox]\nadapter = \"noop\"\n").await;
    ask.register(&on_stop("echo ran > marker.txt"));
    let output = ask.run(&[]).await;
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("could not be confined"),
        "{}",
        stderr(&output)
    );
    assert!(
        !ask.marker("marker.txt"),
        "an unconfinable check must not run"
    );
    assert_eq!(ask.posts().await, 1);
}

#[tokio::test]
async fn a_registration_that_cannot_be_proved_stops_the_run_before_any_provider_request() {
    if !landlock_ready("hooks_bad_registration") {
        return;
    }
    let valid = on_stop("echo ran > marker.txt");
    // Malformed content.
    let ask = Ask::new(&["the word"], "").await;
    ask.register("[on_stop\ncommand =");
    let output = ask.run(&[]).await;
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("hook registration"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        ask.posts().await,
        0,
        "no provider request before the registration is proved"
    );

    // Writable by others: untrusted, with a valid alternate source that must NOT be used.
    let ask = Ask::new(&["the word"], "").await;
    ask.register(&valid);
    fs::set_permissions(ask.hooks_path(), fs::Permissions::from_mode(0o666)).unwrap();
    fs::write(ask.root.path().join("config/hooks.toml"), &valid).unwrap();
    let output = ask.run(&[]).await;
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("writable by group or others"),
        "{}",
        stderr(&output)
    );
    assert_eq!(ask.posts().await, 0);
    assert!(!ask.marker("marker.txt"));

    // A redirected source (symlinked rustain directory) is refused, not followed.
    let ask = Ask::new(&["the word"], "").await;
    let real = ask.home.path().join("real-rustain");
    private_dir(&real);
    fs::write(real.join("hooks.toml"), &valid).unwrap();
    fs::set_permissions(real.join("hooks.toml"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_dir_all(ask.home.path().join(".config/rustain")).unwrap();
    std::os::unix::fs::symlink(&real, ask.home.path().join(".config/rustain")).unwrap();
    let output = ask.run(&[]).await;
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("symbolic link"),
        "{}",
        stderr(&output)
    );
    assert_eq!(ask.posts().await, 0);
    assert!(!ask.marker("marker.txt"));
}

#[tokio::test]
async fn a_dry_run_is_plan_mode_and_runs_no_check() {
    if !landlock_ready("hooks_dry_run") {
        return;
    }
    let ask = Ask::new(&["the word"], "").await;
    ask.register(&on_stop("echo ran > marker.txt"));
    let output = ask.run(&["--dry-run"]).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!ask.marker("marker.txt"), "Plan mode admits no check");
}

fn pid_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    unsafe { libc::kill(pid, 0) != 0 }
}

async fn appears(path: &Path) -> String {
    for _ in 0..1000 {
        if let Ok(text) = fs::read_to_string(path)
            && !text.is_empty()
        {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} never appeared", path.display());
}

#[tokio::test]
async fn interrupting_ask_during_a_real_stop_check_stops_its_tree_before_the_exit() {
    if !landlock_ready("hooks_interrupt") {
        return;
    }
    let ask = Ask::new(&["the word"], "").await;
    ask.register(&on_stop(
        "sleep 600 & echo $! > child.pid; echo ready > ready.txt; wait",
    ));
    let mut control = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    let mut child = ask.command(&[]).spawn().expect("launch ask");
    appears(&ask.workspace.join("ready.txt")).await;
    let descendant: i32 = appears(&ask.workspace.join("child.pid"))
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(
        !pid_gone(descendant),
        "the check's descendant runs before the interrupt"
    );
    // SAFETY: signalling the child this test started.
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGINT) };
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("ask exits after the interrupt")
        .unwrap();
    assert_eq!(status.code(), Some(128 + libc::SIGINT));
    // The exit is observed only after the owned tree was stopped.
    assert!(
        pid_gone(descendant),
        "the descendant must be gone when ask has exited"
    );
    assert!(
        control.try_wait().unwrap().is_none(),
        "an unrelated process is untouched"
    );
    control.kill().unwrap();
    let _ = control.wait();
}

// ---- the trusted golden-test driver (AC4, AC6) -------------------------------------------

/// The operator installs the rustain executable, the trusted driver, in a private directory
/// (a build output directory is group-writable and rightly untrusted).
fn install_driver(ask: &mut Ask) -> PathBuf {
    let bin = ask.home.path().join("bin");
    private_dir(&bin);
    let installed = bin.join("rustain");
    fs::copy(env!("CARGO_BIN_EXE_rustain"), &installed).unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
    ask.exe = installed.clone();
    installed
}

fn driver_registration(driver: &Path) -> String {
    format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"__hook-driver\", \"price-jq\", \"/usr/bin/jq\"]\n\
         read_paths = [\"/usr\"]\nresult_protocol = \"driver-v1\"\n",
        driver.display()
    )
}

#[tokio::test]
async fn the_driver_passes_a_working_transform_and_fails_a_changed_one() {
    if !landlock_ready("hooks_driver_golden") || !Path::new("/usr/bin/jq").exists() {
        eprintln!("SKIPPED hooks_driver_golden: needs Landlock ABI 6 and /usr/bin/jq");
        return;
    }
    let mut ask = Ask::new(&["the word"], "").await;
    let driver = install_driver(&mut ask);
    ask.register(&driver_registration(&driver));

    // Multiplication: the real transform gives 6, so the end is released.
    fs::write(ask.workspace.join("price.jq"), ".price * .qty\n").unwrap();
    let output = ask.run(&[]).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stdout(&output).contains("the word"));
    assert_eq!(ask.posts().await, 1);

    // The program changes, not a fixture flag: addition gives 5, a real failed assertion.
    let mut ask = Ask::new(&["the word", "again"], "").await;
    let driver = install_driver(&mut ask);
    ask.register(&driver_registration(&driver));
    fs::write(ask.workspace.join("price.jq"), ".price + .qty\n").unwrap();
    let output = ask.run(&[]).await;
    assert_ne!(output.status.code(), Some(0));
    let err = stderr(&output);
    assert!(err.contains("end-of-turn check did not pass"), "{err}");
    assert!(
        err.contains("produced 5") && err.contains("expected result is 6"),
        "{err}"
    );
    assert_eq!(ask.posts().await, 1, "23.2a never repairs");
}

#[tokio::test]
async fn driver_setup_and_tool_failures_are_infrastructure_failures_not_failed_tests() {
    if !landlock_ready("hooks_driver_infra") || !Path::new("/usr/bin/jq").exists() {
        eprintln!("SKIPPED hooks_driver_infra: needs Landlock ABI 6 and /usr/bin/jq");
        return;
    }
    // Each of these must be a non-success whose reason is not "failed assertion": a program
    // that does not compile, a result that is not a number, a result that merely *looks*
    // like a verdict, excess output and a missing filter.
    let programs: [(&str, Option<&str>); 5] = [
        ("syntax", Some(".price * ")),
        ("string", Some("\"six\"")),
        ("lookalike", Some("\"P\"")),
        ("flood", Some("range(100000)")),
        ("absent", None),
    ];
    for (name, program) in programs {
        let mut ask = Ask::new(&["the word", "again"], "").await;
        let driver = install_driver(&mut ask);
        ask.register(&driver_registration(&driver));
        if let Some(program) = program {
            fs::write(ask.workspace.join("price.jq"), program).unwrap();
        }
        let output = ask.run(&[]).await;
        assert_ne!(output.status.code(), Some(0), "{name}");
        let err = stderr(&output);
        assert!(
            err.contains("end-of-turn check did not pass"),
            "{name}: {err}"
        );
        assert!(
            !err.contains("failed assertion"),
            "{name} must not read as a failed test: {err}"
        );
        assert!(err.contains("unclassified"), "{name}: {err}");
        assert_eq!(ask.posts().await, 1, "{name}: never repaired");
    }
}

#[tokio::test]
async fn the_driver_mode_is_refused_for_any_program_but_the_trusted_driver() {
    if !landlock_ready("hooks_driver_identity") {
        return;
    }
    let ask = Ask::new(&["the word"], "").await;
    ask.register(&format!(
        "{}result_protocol = \"driver-v1\"\n",
        on_stop("echo P >&3; exit 0")
    ));
    let output = ask.run(&[]).await;
    assert_ne!(output.status.code(), Some(0));
    assert!(stderr(&output).contains("driver-v1"), "{}", stderr(&output));
    assert_eq!(ask.posts().await, 0);
}
