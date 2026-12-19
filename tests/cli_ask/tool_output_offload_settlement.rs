//! Story 23.3r — hook-ordered settlement of tool-output offload, through the real
//! `rustain ask` front door (a child module of the 23.3 witness file: it shares that file's
//! loopback Anthropic provider, fixtures and session store harness).
//!
//! Every witness runs the pinned binary (built with `tool-output-offload` and
//! `test-instrumentation`) against a scripted loopback model, with the operator's real
//! `hooks.toml` registering confined checks that the test holds and releases through files in
//! the workspace. Nothing replaces a check's verdict, calls the publisher, the fold or the
//! sweep directly, or sleeps to "prove" an order: a held check, an unreleased provider
//! continuation or a stopped pipe is the barrier, and the evidence is the private object store,
//! the live event stream, the provider requests and the saved session files.
//!
//! The test-instrumentation seams used here (see `RUSTAIN_TEST_TOOL_TRACE`,
//! `RUSTAIN_TEST_OFFLOAD_RECEIPT_FAULT`, `RUSTAIN_TEST_OFFLOAD_ACCEPTED_READ_FAULT`) only observe
//! the order of the real scheduler, or refuse one real storage step while a named file exists.
//!
//! * `after_tool_settles_before_first_issuance` — AC1
//! * `after_tool_preserves_both_error_shapes_and_refuses_partial_publication` — AC2
//! * `stop_repair_reuses_settled_tool_result_once` — AC3
//! * `ask_settles_offloads_at_turn_end`, `ask_settles_after_provider_and_renderer_failure`,
//!   `unreadable_accepted_issuances_retain_without_grant` — AC4 (native `ask` leg)

use super::*;

use std::process::ExitStatus;
use tokio::io::AsyncReadExt;

// ───────────────────────── harness ─────────────────────────

/// A hook-capable host needs Landlock ABI 6 (the confinement of a registered check).
fn hooks_ready(test: &str) -> bool {
    if require_landlock(test, 6) {
        return true;
    }
    eprintln!("SKIPPED {test}: Landlock ABI 6 is unavailable (the registered checks are confined)");
    false
}

fn sh() -> String {
    fs::canonicalize("/usr/bin/sh")
        .unwrap()
        .display()
        .to_string()
}

/// The operator's private `HOME`: the only place hooks can be registered.
struct Operator {
    home: tempfile::TempDir,
}

fn operator_home(world: &mut World) -> Operator {
    let home = tempfile::tempdir_in(env!("HOME")).unwrap();
    for dir in [".config", ".config/rustain", "bin"] {
        let path = home.path().join(dir);
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    world
        .envs
        .push(("HOME".into(), home.path().display().to_string()));
    Operator { home }
}

impl Operator {
    fn register(&self, toml: &str) {
        let path = self.home.path().join(".config/rustain/hooks.toml");
        fs::write(&path, toml).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// The operator installs the rustain executable, the trusted driver of the stop check.
    fn install_driver(&self, world: &mut World) -> PathBuf {
        let installed = self.home.path().join("bin/rustain");
        fs::copy(env!("CARGO_BIN_EXE_rustain"), &installed).unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
        world.exe = Some(installed.clone());
        installed
    }
}

fn phase(name: &str, script: &str) -> String {
    format!(
        "[{name}]\ncommand = \"{}\"\nargs = [\"-c\", {script:?}]\nread_paths = [\"/usr\"]\n",
        sh()
    )
}

fn driver_phase(driver: &Path) -> String {
    format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"__hook-driver\", \"price-jq\", \"/usr/bin/jq\"]\n\
         read_paths = [\"/usr\"]\nresult_protocol = \"driver-v1\"\n",
        driver.display()
    )
}

/// A real check that records each run, announces itself and holds until the test releases it.
fn held_check(tag: &str, verdict: i32) -> String {
    format!(
        "echo run >> {tag}-runs; echo $$ > {tag}-started; \
         while [ ! -e {tag}-release ]; do /usr/bin/sleep 0.05; done; exit {verdict}"
    )
}

/// A recording check that settles at once.
fn counting_check(tag: &str, verdict: i32) -> String {
    format!("echo run >> {tag}-runs; exit {verdict}")
}

fn runs(world: &World, tag: &str) -> usize {
    fs::read_to_string(world.workspace.join(format!("{tag}-runs")))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

/// The test's own barrier: provider continuation `index` is held until released.
#[derive(Clone, Default)]
struct Gate {
    arrived: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl Gate {
    /// Called on the provider's request thread: announce, then wait for the release.
    fn hold(&self) {
        self.arrived.store(true, Ordering::SeqCst);
        let started = Instant::now();
        while !self.release.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(90) {
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn arrived(&self) -> bool {
        self.arrived.load(Ordering::SeqCst)
    }

    fn open(&self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

/// A running `ask` with captured streams.
struct Live {
    child: tokio::process::Child,
    out: Arc<Mutex<Vec<u8>>>,
    err: Arc<Mutex<Vec<u8>>>,
    out_task: Option<tokio::task::JoinHandle<()>>,
    err_task: Option<tokio::task::JoinHandle<()>>,
}

struct Finished {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Finished {
    fn all(&self) -> String {
        // The failure text is what a diagnosis needs: the stream's tool results are long.
        let events: Vec<&str> = self
            .stdout
            .lines()
            .map(|line| &line[..line.len().min(160)])
            .collect();
        format!(
            "status {}\n{}\n{}",
            self.status,
            events.join("\n"),
            self.stderr
        )
    }

    fn assert_ok(&self) {
        assert!(self.status.success(), "expected success: {}", self.all());
    }

    fn assert_failed(&self) {
        assert!(!self.status.success(), "expected failure: {}", self.all());
    }

    fn session(&self) -> String {
        let marker = "--session ";
        let at = self
            .stderr
            .find(marker)
            .unwrap_or_else(|| panic!("no session hint: {}", self.all()));
        self.stderr[at + marker.len()..]
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    }
}

fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    sink: Arc<Mutex<Vec<u8>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    })
}

impl Live {
    fn start(mut command: tokio::process::Command) -> Self {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().expect("launch ask");
        let (out, err) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        );
        let out_task = pump(child.stdout.take().unwrap(), out.clone());
        let err_task = pump(child.stderr.take().unwrap(), err.clone());
        Self {
            child,
            out,
            err,
            out_task: Some(out_task),
            err_task: Some(err_task),
        }
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.err.lock().unwrap()).into_owned()
    }

    fn pid(&self) -> i32 {
        self.child.id().expect("a running child") as i32
    }

    fn interrupt(&self) {
        // SAFETY: a plain signal to the child this handle owns.
        unsafe { libc::kill(self.pid(), libc::SIGINT) };
    }

    /// Wait for `ready`, failing loudly if the process ends first.
    async fn wait_until(&mut self, what: &str, mut ready: impl FnMut() -> bool) {
        let started = Instant::now();
        while !ready() {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "ask exited ({status}) before {what}: {}\n{}",
                    self.stdout(),
                    self.stderr()
                );
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "timed out waiting for {what}: {}\n{}",
                self.stdout(),
                self.stderr()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Close the read end of stdout: the renderer's next write fails.
    async fn close_stdout(&mut self) {
        if let Some(task) = self.out_task.take() {
            task.abort();
            let _ = task.await;
        }
    }

    async fn finish(mut self) -> Finished {
        let status = tokio::time::timeout(Duration::from_secs(90), self.child.wait())
            .await
            .expect("ask did not exit within its bound")
            .expect("wait for ask");
        if let Some(task) = self.out_task.take() {
            let _ = task.await;
        }
        if let Some(task) = self.err_task.take() {
            let _ = task.await;
        }
        let stdout = String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned();
        let stderr = String::from_utf8_lossy(&self.err.lock().unwrap()).into_owned();
        Finished {
            status,
            stdout,
            stderr,
        }
    }
}

fn live_command(
    world: &World,
    server: &Server,
    session: Option<&str>,
    prompt: &str,
    flags: &[&str],
) -> tokio::process::Command {
    world.write_config(&server.base());
    let mut command = world.command();
    if let Some(session) = session {
        command.args(["--session", session]);
    }
    command
        .args(["ask", prompt])
        .args(flags)
        .args(["--output-format", "stream-json"])
        .env("RUSTAIN_LOG", "debug");
    command
}

/// `(call id, content, is_error)` of every `tool_result` line of a stream-json stdout.
fn stream_results(stdout: &str) -> Vec<(String, String, bool)> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "tool_result")
        .map(|event| {
            (
                event["id"].as_str().unwrap_or_default().to_owned(),
                event["result"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                event["result"]["is_error"].as_bool().unwrap_or(false),
            )
        })
        .collect()
}

fn pairs(world: &World) -> usize {
    world.objects("receipt").len()
}

fn store_is_empty(world: &World, context: &str) {
    assert!(
        world.objects("receipt").is_empty() && world.objects("body").is_empty(),
        "{context}: the store holds {:?} / {:?}",
        world.objects("receipt"),
        world.objects("body")
    );
}

fn one_handle(text: &str) -> String {
    let mut handles = handles_in(text);
    assert_eq!(handles.len(), 1, "exactly one reference in: {text}");
    handles.remove(0)
}

fn trace_lines(world: &World) -> Vec<String> {
    fs::read_to_string(world.root.path().join("trace.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn with_trace(world: &mut World) {
    world.envs.push((
        "RUSTAIN_TEST_TOOL_TRACE".into(),
        world.root.path().join("trace.log").display().to_string(),
    ));
}

/// A named file that, while it exists, makes the real store refuse one step.
fn fault(world: &mut World, var: &str, file: &str) -> PathBuf {
    let path = world.root.path().join(file);
    world
        .envs
        .push((var.to_owned(), path.display().to_string()));
    path
}

fn lower_threshold(world: &World, bytes: usize) {
    fs::write(
        world.root.path().join("config/extra.toml"),
        format!("[tool_output]\noffload_threshold_bytes = {bytes}\n"),
    )
    .unwrap();
}

/// A resumed turn in which the model reads `handle` once at `offset`. Returns the replayed
/// results of the saved history (the first request) and the page.
async fn resumed_page(
    world: &World,
    session: &str,
    handle: &str,
    offset: u64,
) -> (Vec<Res>, Res, Vec<Value>) {
    let turn = world
        .ask(
            tools_then_text(
                vec![call(
                    "r-1",
                    "ReadToolOutput",
                    json!({"reference": handle, "offset": offset}),
                )],
                "RESUMED-READ-DONE",
            ),
            Some(session),
            "read the reference",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    for (at, body) in bodies.iter().enumerate() {
        assert_paired(body, &format!("resumed request {at}"));
    }
    let replay = all_results(&bodies[0]);
    let page = last_results(&bodies[1]).remove(0);
    (replay, page, bodies)
}

/// Settle every side effect a test left behind before the temp dirs go.
fn allow_writes(world: &World) {
    for dir in walk(&world.store_root()) {
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
    }
    let _ = fs::set_permissions(world.store_root(), fs::Permissions::from_mode(0o700));
}

/// Refuse every later session write: the final save of the turn is deterministically
/// refused, while the private object directories stay writable (a sweep still works).
fn refuse_session_writes(world: &World) {
    let mut dirs = vec![world.store_root()];
    dirs.extend(walk(&world.store_root()).into_iter().filter(|dir| {
        fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
            && !dir.components().any(|c| c.as_os_str() == "tool-output")
    }));
    for dir in dirs {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    }
}

// ───────────────────────── AC1: after-tool precedes issue ─────────────────────────

struct Held {
    world: World,
    _operator: Operator,
    finished: Finished,
    bodies: Vec<Value>,
}

/// One real `Read` of `fixture` with a registered after-tool check that holds until the test
/// releases it. While the check holds, nothing about the call may have been published.
async fn run_held(fixture: &Fixture, verdict: i32, fault_receipt: bool) -> Held {
    let mut world = World::new();
    let operator = operator_home(&mut world);
    operator.register(&phase("after_tool", &held_check("post", verdict)));
    with_trace(&mut world);
    if fault_receipt {
        fault(
            &mut world,
            "RUSTAIN_TEST_OFFLOAD_RECEIPT_FAULT",
            "receipt.fault",
        );
        fs::write(world.root.path().join("receipt.fault"), "").unwrap();
    }
    world.write_file("big.txt", &fixture.file);
    let server = Server::start(tools_then_text(
        vec![call("t-big", "Read", world.read_input("big.txt"))],
        "HELD-DONE",
    ));
    let command = live_command(&world, &server, None, "read the file", &["--yolo"]);
    let mut live = Live::start(command);
    let started = world.workspace.join("post-started");
    live.wait_until("the real after-tool check to start", || started.exists())
        .await;

    // Held: the tool ran (the scheduler saw its result) and the check owns the call.
    let trace = trace_lines(&world);
    assert!(
        trace.iter().any(|l| l == "executed t-big result-ok"),
        "the call executed: {trace:?}"
    );
    assert!(
        !trace.iter().any(|l| l.starts_with("settled t-big")),
        "the check has not settled: {trace:?}"
    );
    assert_eq!(runs(&world, "post"), 1, "the check launched once");
    store_is_empty(&world, "while the after-tool check is held");
    assert_eq!(
        server.bodies().len(),
        1,
        "no continuation request while the check is held"
    );
    assert!(
        stream_results(&live.stdout()).is_empty(),
        "no terminal result while the check is held: {}",
        live.stdout()
    );

    fs::write(world.workspace.join("post-release"), "").unwrap();
    let finished = live.finish().await;
    let bodies = server.bodies();
    Held {
        world,
        _operator: operator,
        finished,
        bodies,
    }
}

/// [AC1] While a real, registered after-tool check owns the call, no result object, receipt,
/// terminal event, saved result or continuation request exists. After it settles, T bytes stay
/// inline and unchanged, and T+1 yields one bounded excerpt with a readable reference whose
/// first terminal observation, next provider request and saved result agree. A failed
/// assertion is reported beside the result and neither rewrites bytes nor reruns the producer;
/// a refused receipt commit is a visible failure with no body and no reference.
#[tokio::test]
async fn after_tool_settles_before_first_issuance() {
    const NAME: &str = "after_tool_settles_before_first_issuance";
    if !landlock(NAME) || !hooks_ready(NAME) {
        return;
    }

    // T+1 with a passing check: one issuance, after the check.
    let plus = fixture_exact(T + 1, "ENDMARK-AC1-PLUS");
    let held = run_held(&plus, 0, false).await;
    held.finished.assert_ok();
    assert_eq!(held.bodies.len(), 2, "{}", held.finished.all());
    let result = last_results(&held.bodies[1]).remove(0);
    let handle = one_handle(&result.content);
    assert!(
        result.content.starts_with("[output truncated"),
        "{}",
        result.content
    );
    assert!(result.content.len() < 2 * EXCERPT, "bounded");
    assert!(!result.content.contains("ENDMARK-AC1-PLUS"));
    assert_eq!(held.world.objects("body").len(), 1);
    assert_eq!(pairs(&held.world), 1, "committed after the check settled");
    assert_eq!(
        runs(&held.world, "post"),
        1,
        "the producer ran once, its check once"
    );
    let trace = trace_lines(&held.world);
    let order: Vec<&str> = trace.iter().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(order, ["executed", "settled"], "{trace:?}");
    // The first terminal observation carries the same projection the provider was sent.
    let streamed = stream_results(&held.finished.stdout);
    assert_eq!(streamed.len(), 1, "{}", held.finished.all());
    assert_eq!(streamed[0].0, "t-big");
    assert_eq!(
        streamed[0].1, result.content,
        "terminal event = provider request"
    );
    // The saved result is the same projection, and the reference is a fully readable pair.
    let session = held.finished.session();
    let (replay, page, _) = resumed_page(&held.world, &session, &handle, 0).await;
    assert_eq!(
        replay
            .iter()
            .find(|r| r.id == "t-big")
            .map(|r| r.content.as_str()),
        Some(result.content.as_str()),
        "the saved row is the issued projection"
    );
    assert!(
        page.content.contains(&plus.read[..200]),
        "{}",
        &page.content[..300]
    );
    assert!(!page.is_error);

    // Exactly T bytes: inline, unchanged, never a pair, whatever the check does.
    let exact = fixture_exact(T, "ENDMARK-AC1-EXACT");
    let held = run_held(&exact, 0, false).await;
    held.finished.assert_ok();
    let result = last_results(&held.bodies[1]).remove(0);
    assert_eq!(result.content, exact.read, "exactly T bytes stay unchanged");
    assert!(handles_in(&result.content).is_empty());
    store_is_empty(&held.world, "after an exactly-T result");

    // A failed assertion reports beside the result; the clipped tail stays only on the page.
    let tail = "TAILMARK-AC1-FAILED-5513";
    let failing = fixture_exact(T + 4096, tail);
    let held = run_held(&failing, 1, false).await;
    held.finished.assert_ok();
    assert!(
        held.finished
            .stderr
            .contains("Hook: the after-tool check for Read did not pass"),
        "{}",
        held.finished.stderr
    );
    let result = last_results(&held.bodies[1]).remove(0);
    let handle = one_handle(&result.content);
    assert!(!result.is_error);
    assert_eq!(runs(&held.world, "post"), 1, "the producer is not rerun");
    for (what, text) in [
        ("the excerpt", result.content.as_str()),
        ("the notice", held.finished.stderr.as_str()),
        ("the replayed request", &held.bodies[1].to_string()),
    ] {
        assert!(!text.contains(tail), "the clipped tail leaked into {what}");
    }
    held.world.assert_absent_from_history(tail);
    let session = held.finished.session();
    let at = (failing.read.len() - 400) as u64;
    let (_, page, _) = resumed_page(&held.world, &session, &handle, at).await;
    assert!(
        page.content.contains(tail),
        "the tail is on an authorized page"
    );

    // The receipt commit is refused: visible failure, never the body, never a reference.
    let refused = fixture_exact(T + 1, "ENDMARK-AC1-REFUSED");
    let held = run_held(&refused, 0, true).await;
    held.finished.assert_ok();
    let result = last_results(&held.bodies[1]).remove(0);
    assert!(result.is_error, "{}", result.content);
    assert!(
        result.content.contains("could not be stored"),
        "{}",
        result.content
    );
    assert!(handles_in(&result.content).is_empty());
    assert!(!result.content.contains("ENDMARK-AC1-REFUSED"));
    store_is_empty(&held.world, "after a refused receipt commit");
}

// ───────────────────────── AC2: errors are results, cancellation is not ─────────────────────────

fn long_edit_target(world: &World) -> String {
    let mut parts = Vec::new();
    for n in 0..5 {
        parts.push(format!("{}{n}", "d".repeat(220)));
    }
    let dir = world.workspace.join(parts.join("/"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("target.txt"), "alpha beta\n").unwrap();
    format!("{}/target.txt", parts.join("/"))
}

/// [AC2] An executed call flagged as an error and an executed call whose invocation failed
/// are both results: each runs its eligible check once, is projected after it with its error
/// status intact in the live request, the resumed request and the authorized pages, and a
/// notice is not the tool error. A denied call runs no check and issues nothing; cancellation
/// while the check owns its process cannot yield a reference; a refused commit is a visible
/// failure with neither body nor reference; a successful `ReadToolOutput` suppresses the
/// checks of its batch where a clean turn launches them.
#[tokio::test]
async fn after_tool_preserves_both_error_shapes_and_refuses_partial_publication() {
    const NAME: &str = "after_tool_preserves_both_error_shapes_and_refuses_partial_publication";
    if !landlock(NAME) || !hooks_ready(NAME) {
        return;
    }
    const LOW: usize = 1000;

    // Both shapes, a failing check beside them.
    let mut world = World::new();
    let operator = operator_home(&mut world);
    operator.register(&phase("after_tool", &counting_check("post", 1)));
    with_trace(&mut world);
    lower_threshold(&world, LOW);
    let target = long_edit_target(&world);
    let turn = world
        .ask(
            tools_then_text(
                vec![
                    call(
                        "e-flag",
                        "Bash",
                        json!({"command": "head -c 3000 /dev/zero | tr '\\0' 'a'; echo FLAGGED-TAIL; exit 3"}),
                    ),
                    call(
                        "e-err",
                        "Edit",
                        json!({"file_path": target, "old_string": "gamma", "new_string": "delta"}),
                    ),
                ],
                "ERRORS-DONE",
            ),
            None,
            "run the failing calls",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let bodies = turn.server.bodies();
    assert_eq!(bodies.len(), 2, "{}", turn.ran.all());
    assert_paired(&bodies[1], "live request");
    // Distinct pre-projection variants, observed through dispatch.
    let trace = trace_lines(&world);
    assert!(
        trace.contains(&"executed e-flag result-flagged-error".to_owned()),
        "{trace:?}"
    );
    assert!(
        trace.contains(&"executed e-err invocation-error".to_owned()),
        "{trace:?}"
    );
    assert_eq!(runs(&world, "post"), 2, "one check per eligible execution");
    let results = last_results(&bodies[1]);
    let session = turn.ran.session();
    for res in &results {
        assert!(
            res.is_error,
            "{}: still an error in the live request",
            res.id
        );
        assert!(
            !res.content.contains("Hook:"),
            "a notice is not the tool error"
        );
    }
    assert!(!results[0].content.contains("FLAGGED-TAIL"));
    assert_eq!(world.objects("receipt").len(), 2);
    for res in &results {
        let handle = one_handle(&res.content);
        let (replay, page, _) = resumed_page(&world, &session, &handle, 0).await;
        let saved = replay
            .iter()
            .find(|r| r.id == res.id)
            .expect("replayed row");
        assert!(saved.is_error, "{}: still an error after a resume", res.id);
        assert_eq!(saved.content, res.content);
        assert!(
            page.content.contains("original result: error"),
            "{}",
            &page.content[..200]
        );
        assert!(
            page.is_error,
            "{}: the authorized page keeps the error status",
            res.id
        );
    }

    // A denied call is no execution: no check, no pair.
    let mut world = World::new();
    let operator = operator_home(&mut world);
    operator.register(&phase("after_tool", &counting_check("post", 0)));
    with_trace(&mut world);
    lower_threshold(&world, LOW);
    let turn = world
        .ask(
            tools_then_text(
                vec![call(
                    "denied",
                    "Bash",
                    json!({"command": "head -c 3000 /dev/zero | tr '\\0' 'c'"}),
                )],
                "DENIED-DONE",
            ),
            None,
            "run the denied call",
            &[],
        )
        .await;
    turn.ran.assert_exit(0);
    assert_eq!(
        runs(&world, "post"),
        0,
        "a denied call runs no after-tool check"
    );
    assert!(
        trace_lines(&world)
            .iter()
            .all(|l| !l.starts_with("executed"))
    );
    store_is_empty(&world, "after a denied call");
    drop(operator);

    // Interruption while the check owns its process: no reference can come out of it.
    let mut world = World::new();
    let operator = operator_with(&mut world, &phase("after_tool", &held_check("post", 0)));
    with_trace(&mut world);
    lower_threshold(&world, LOW);
    let server = Server::start(tools_then_text(
        vec![call(
            "t-int",
            "Bash",
            json!({"command": "head -c 3000 /dev/zero | tr '\\0' 'i'"}),
        )],
        "NEVER",
    ));
    let mut live = Live::start(live_command(&world, &server, None, "run it", &["--yolo"]));
    let started = world.workspace.join("post-started");
    live.wait_until("the after-tool check to start", || started.exists())
        .await;
    let check_pid: i32 = fs::read_to_string(&started)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    live.interrupt();
    let finished = live.finish().await;
    finished.assert_failed();
    assert!(
        !Path::new(&format!("/proc/{check_pid}")).exists(),
        "the check's process is gone when ask exits"
    );
    store_is_empty(&world, "after an interruption during the check");
    assert!(
        stream_results(&finished.stdout).is_empty(),
        "{}",
        finished.all()
    );
    assert_eq!(
        server.bodies().len(),
        1,
        "no continuation after the interruption"
    );
    world.assert_absent_from_history("tout1-");
    drop(operator);

    // A refused commit is a visible failure on the error shape, never the body.
    let mut world = World::new();
    let operator = operator_with(&mut world, &phase("after_tool", &counting_check("post", 0)));
    lower_threshold(&world, LOW);
    let file = fault(
        &mut world,
        "RUSTAIN_TEST_OFFLOAD_RECEIPT_FAULT",
        "receipt.fault",
    );
    fs::write(&file, "").unwrap();
    let turn = world
        .ask(
            tools_then_text(
                vec![call(
                    "e-refused",
                    "Bash",
                    json!({"command": "head -c 3000 /dev/zero | tr '\\0' 'r'; echo REFUSED-TAIL; exit 5"}),
                )],
                "REFUSED-DONE",
            ),
            None,
            "run the call",
            &["--yolo"],
        )
        .await;
    turn.ran.assert_exit(0);
    let result = last_results(&turn.server.bodies()[1]).remove(0);
    assert!(result.is_error, "{}", result.content);
    assert!(
        result.content.contains("could not be stored"),
        "{}",
        result.content
    );
    assert!(!result.content.contains("REFUSED-TAIL") && handles_in(&result.content).is_empty());
    assert_eq!(runs(&world, "post"), 1);
    store_is_empty(&world, "after a refused commit");
    drop(operator);

    // A successful ReadToolOutput suppresses every check of its batch; a clean turn launches.
    let mut world = World::new();
    let operator = operator_with(&mut world, &phase("after_tool", &counting_check("post", 0)));
    let fixture = fixture_exact(T + 1, "ENDMARK-AC2-TAINT");
    world.write_file("big.txt", &fixture.file);
    let first = world
        .ask(
            tools_then_text(
                vec![call("t-big", "Read", world.read_input("big.txt"))],
                "FIRST-DONE",
            ),
            None,
            "read the file",
            &["--yolo"],
        )
        .await;
    first.ran.assert_exit(0);
    let handle = one_handle(&last_results(&first.server.bodies()[1]).remove(0).content);
    let session = first.ran.session();
    assert_eq!(
        runs(&world, "post"),
        1,
        "a clean eligible call launches its check"
    );
    let tainted = world
        .ask(
            tools_then_text(
                vec![
                    call(
                        "reread",
                        "ReadToolOutput",
                        json!({"reference": handle, "offset": 0}),
                    ),
                    call("later", "Bash", json!({"command": "echo LATER-CALL"})),
                ],
                "TAINT-DONE",
            ),
            Some(session.as_str()),
            "read the reference and run a command",
            &["--yolo"],
        )
        .await;
    tainted.ran.assert_exit(0);
    assert_eq!(
        runs(&world, "post"),
        1,
        "no check ran on or after the successful read-back"
    );
    let clean = world
        .ask(
            tools_then_text(
                vec![call("clean", "Bash", json!({"command": "echo CLEAN"}))],
                "CLEAN-DONE",
            ),
            None,
            "run one command",
            &["--yolo"],
        )
        .await;
    clean.ran.assert_exit(0);
    assert_eq!(
        runs(&world, "post"),
        2,
        "the same check launches in a clean turn"
    );
    drop(operator);
}

/// An operator home with `toml` registered.
fn operator_with(world: &mut World, toml: &str) -> Operator {
    let operator = operator_home(world);
    operator.register(toml);
    operator
}

// ───────────────────────── AC3: stop steers the turn, not the stored body ─────────────────────────

fn price_world() -> (World, Operator) {
    let mut world = World::new();
    let operator = operator_home(&mut world);
    let driver = operator.install_driver(&mut world);
    operator.register(&format!(
        "{}{}",
        driver_phase(&driver),
        phase("after_tool", &held_check("post", 0))
    ));
    with_trace(&mut world);
    (world, operator)
}

fn count_receipts_in(store: &Path) -> usize {
    files(store)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "receipt"))
        .count()
}

const REPAIR_MARK: &str = "[Untrusted output of the operator's end-of-turn check]";

/// [AC3] A real after-tool check settles before the first issuance; then a real stop check fails
/// its first assertion at the genuine end, the feedback is durably folded, and the one repair
/// request carries the original excerpt, reference, order and error bit (never an expanded
/// body or a second issuance); the repaired work passes a settled recheck. A second failed
/// check, a refused fold and an interruption each leave a non-success with no extra repair.
#[tokio::test]
async fn stop_repair_reuses_settled_tool_result_once() {
    const NAME: &str = "stop_repair_reuses_settled_tool_result_once";
    if !landlock(NAME) || !hooks_ready(NAME) || !Path::new("/usr/bin/jq").exists() {
        eprintln!("SKIPPED {NAME}: needs Landlock ABI 6 and /usr/bin/jq");
        return;
    }
    let fixture = fixture_exact(T + 1, "ENDMARK-AC3");

    // The model repairs the work after one failed stop assertion.
    let (world, operator) = price_world();
    world.write_file("big.txt", &fixture.file);
    world.write_file("price.jq", ".price + .qty\n");
    let fix = world.path_of("price.jq");
    let store = world.store_root();
    let seen_at_continuation = Arc::new(Mutex::new(Vec::new()));
    let (read_input, seen) = (world.read_input("big.txt"), seen_at_continuation.clone());
    let server = Server::start(move |index, _| match index {
        0 => tools_step(&[call("t-big", "Read", read_input.clone())]),
        1 => {
            seen.lock().unwrap().push(count_receipts_in(&store));
            text_step("first try")
        }
        2 => tools_step(&[call(
            "t-fix",
            "Write",
            json!({"file_path": fix, "content": ".price * .qty\n"}),
        )]),
        _ => text_step("fixed"),
    });
    let mut live = Live::start(live_command(
        &world,
        &server,
        None,
        "read the file",
        &["--yolo"],
    ));
    let started = world.workspace.join("post-started");
    live.wait_until("the real after-tool check to hold", || started.exists())
        .await;
    store_is_empty(&world, "while the after-tool check is held");
    assert_eq!(server.bodies().len(), 1, "no continuation while it is held");
    fs::write(world.workspace.join("post-release"), "").unwrap();
    let finished = live.finish().await;
    finished.assert_ok();
    assert_eq!(
        *seen_at_continuation.lock().unwrap(),
        [1],
        "first issuance preceded the continuation"
    );
    let bodies = server.bodies();
    assert_eq!(
        bodies.len(),
        4,
        "first try, the one repair, the continuation, and the rest: {}",
        finished.all()
    );
    let original = last_results(&bodies[1]).remove(0);
    let handle = one_handle(&original.content);
    for (at, body) in bodies.iter().enumerate().skip(1) {
        assert_paired(body, &format!("request {at}"));
        let t_big: Vec<_> = all_results(body)
            .into_iter()
            .filter(|r| r.id == "t-big")
            .collect();
        assert_eq!(t_big.len(), 1, "request {at}");
        assert_eq!(
            t_big[0].content, original.content,
            "request {at}: the same bounded form"
        );
        assert_eq!(t_big[0].is_error, original.is_error, "request {at}");
        assert_eq!(
            handles_in(&body.to_string()),
            vec![handle.clone(); handles_in(&body.to_string()).len()]
        );
    }
    assert!(
        !bodies[1].to_string().contains(REPAIR_MARK),
        "no feedback before the check"
    );
    assert!(
        bodies[2].to_string().contains(REPAIR_MARK),
        "the repair carries the labelled feedback"
    );
    assert!(
        !bodies[2].to_string().contains("ENDMARK-AC3"),
        "never an expanded body"
    );
    assert_eq!(world.objects("receipt").len(), 1, "no second issuance");
    assert_eq!(
        runs(&world, "post"),
        2,
        "the read and the repair write each ran the check once"
    );
    let session = finished.session();
    let (replay, page, resumed) = resumed_page(&world, &session, &handle, 0).await;
    assert!(
        page.content.contains(&fixture.read[..200]),
        "the original authorized page"
    );
    assert!(
        resumed[0].to_string().contains(REPAIR_MARK),
        "the synthetic feedback is in accepted history"
    );
    assert_eq!(
        replay
            .iter()
            .find(|r| r.id == "t-big")
            .map(|r| r.content.as_str()),
        Some(original.content.as_str())
    );
    drop(operator);

    // The model never fixes the work: one repair, then a terminal non-success.
    let (world, operator) = price_world();
    world.write_file("big.txt", &fixture.file);
    world.write_file("price.jq", ".price + .qty\n");
    fs::write(world.workspace.join("post-release"), "").unwrap();
    let read_input = world.read_input("big.txt");
    let server = Server::start(move |index, _| match index {
        0 => tools_step(&[call("t-big", "Read", read_input.clone())]),
        1 => text_step("first try"),
        _ => text_step("second try"),
    });
    let command = live_command(&world, &server, None, "read the file", &["--yolo"]);
    let finished = Live::start(command).finish().await;
    finished.assert_failed();
    assert!(finished.stderr.contains("produced 5"), "{}", finished.all());
    assert_eq!(server.bodies().len(), 3, "exactly one repair request");
    assert_eq!(world.objects("receipt").len(), 1);
    drop(operator);

    // A refused fold makes no repair and no success.
    let (world, operator) = price_world();
    world.write_file("big.txt", &fixture.file);
    world.write_file("price.jq", ".price + .qty\n");
    fs::write(world.workspace.join("post-release"), "").unwrap();
    let read_input = world.read_input("big.txt");
    let store = world.store_root();
    let server = Server::start(move |index, _| match index {
        0 => tools_step(&[call("t-big", "Read", read_input.clone())]),
        _ => {
            // The history owner's save is refused from here on: the fold cannot be durable.
            let mut dirs = vec![store.clone()];
            dirs.extend(walk(&store).into_iter().filter(|d| {
                fs::symlink_metadata(d).is_ok_and(|m| m.is_dir())
                    && !d.components().any(|c| c.as_os_str() == "tool-output")
            }));
            for dir in dirs {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o500));
            }
            text_step("first try")
        }
    });
    let command = live_command(&world, &server, None, "read the file", &["--yolo"]);
    let finished = Live::start(command).finish().await;
    allow_writes(&world);
    finished.assert_failed();
    assert_eq!(
        server.bodies().len(),
        2,
        "a refused fold buys no repair: {}",
        finished.all()
    );
    drop(operator);

    // An interruption during the repair request ends in a non-success with no further request.
    let (world, operator) = price_world();
    world.write_file("big.txt", &fixture.file);
    world.write_file("price.jq", ".price + .qty\n");
    fs::write(world.workspace.join("post-release"), "").unwrap();
    let gate = Gate::default();
    let (read_input, held) = (world.read_input("big.txt"), gate.clone());
    let server = Server::start(move |index, _| match index {
        0 => tools_step(&[call("t-big", "Read", read_input.clone())]),
        1 => text_step("first try"),
        _ => {
            held.hold();
            text_step("late")
        }
    });
    let mut live = Live::start(live_command(
        &world,
        &server,
        None,
        "read the file",
        &["--yolo"],
    ));
    live.wait_until("the repair request", || gate.arrived())
        .await;
    live.interrupt();
    let finished = live.finish().await;
    gate.open();
    finished.assert_failed();
    assert_eq!(server.bodies().len(), 3, "the repair request was the last");
    drop(operator);
}

// ───────────────────────── AC4: turn-end ownership (native ask) ─────────────────────────

/// A plain world (no hooks) plus a session whose first turn issued and saved one reference.
async fn world_with_adopted(file: &str, marker: &str) -> (World, String, String, Fixture) {
    let world = World::new();
    let fixture = fixture_exact(T + 1, marker);
    let (session, handle) = offloaded_session(&world, file, &fixture).await;
    assert_eq!(
        pairs(&world),
        1,
        "the earlier turn's pair is adopted and kept"
    );
    (world, session, handle, fixture)
}

fn read_calls(world: &World, file: &str) -> Vec<Call> {
    vec![call("t-new", "Read", world.read_input(file))]
}

/// A second turn on `session` that reads `file` (a new oversized result) and then waits at the
/// provider's continuation until `gate` opens.
fn held_continuation(world: &World, file: &str, gate: &Gate, then: Step) -> Server {
    let (calls, held) = (read_calls(world, file), gate.clone());
    let then = Arc::new(Mutex::new(Some(then)));
    Server::start(move |index, _| {
        if index == 0 {
            tools_step(&calls)
        } else {
            held.hold();
            then.lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| text_step("AGAIN"))
        }
    })
}

/// [AC4, native `ask`] A turn that issued a reference settles before `ask` returns: on a normal
/// end the adopted pair stays readable and nothing else remains; under a live interruption or a
/// refused final save the turn's unadopted pair is gone at process exit, before any later
/// prompt, and the earlier saved pair survives.
#[tokio::test]
async fn ask_settles_offloads_at_turn_end() {
    const NAME: &str = "ask_settles_offloads_at_turn_end";
    if !landlock(NAME) {
        return;
    }
    let second = fixture_exact(T + 1, "ENDMARK-AC4-SECOND");

    // Normal end: both pairs are accepted and readable; no orphan.
    let (world, session, first_handle, _) =
        world_with_adopted("one.txt", "ENDMARK-AC4-FIRST").await;
    world.write_file("two.txt", &second.file);
    let gate = Gate::default();
    let server = held_continuation(&world, "two.txt", &gate, text_step("NORMAL-DONE"));
    let mut live = Live::start(live_command(
        &world,
        &server,
        Some(&session),
        "read the second file",
        &["--yolo"],
    ));
    live.wait_until("the continuation request", || gate.arrived())
        .await;
    assert_eq!(
        pairs(&world),
        2,
        "issued, not yet adopted: the pair exists at the hold"
    );
    gate.open();
    let finished = live.finish().await;
    finished.assert_ok();
    assert_eq!(
        pairs(&world),
        2,
        "both pairs match accepted history at process exit"
    );
    let handle = one_handle(&last_results(&server.bodies()[1]).remove(0).content);
    let (_, page, _) = resumed_page(&world, &session, &handle, 0).await;
    assert!(
        page.content.contains(&second.read[..200]),
        "the adopted pair is readable"
    );
    let (_, page, _) = resumed_page(&world, &session, &first_handle, 0).await;
    assert!(
        page.content.contains("row 00001"),
        "the earlier pair is readable"
    );

    // Live interruption: the interrupted turn's pair is deleted before ask exits.
    let (world, session, first_handle, _) =
        world_with_adopted("one.txt", "ENDMARK-AC4-FIRST").await;
    world.write_file("two.txt", &second.file);
    let gate = Gate::default();
    let server = held_continuation(&world, "two.txt", &gate, text_step("NEVER"));
    let mut live = Live::start(live_command(
        &world,
        &server,
        Some(&session),
        "read the second file",
        &["--yolo"],
    ));
    live.wait_until("the continuation request", || gate.arrived())
        .await;
    assert_eq!(
        pairs(&world),
        2,
        "the interrupted turn really issued a pair"
    );
    live.interrupt();
    let finished = live.finish().await;
    gate.open();
    finished.assert_failed();
    assert_eq!(
        pairs(&world),
        1,
        "only the earlier accepted pair remains at exit: {}",
        finished.all()
    );
    assert_eq!(world.objects("body").len(), 1);
    let (_, page, _) = resumed_page(&world, &session, &first_handle, 0).await;
    assert!(
        page.content.contains("row 00001"),
        "the earlier pair is still readable"
    );

    // Refused final save: nothing of the turn was accepted, so its pair is deleted.
    let (world, session, first_handle, _) =
        world_with_adopted("one.txt", "ENDMARK-AC4-FIRST").await;
    world.write_file("two.txt", &second.file);
    let gate = Gate::default();
    let server = held_continuation(&world, "two.txt", &gate, text_step("REFUSED-DONE"));
    let mut live = Live::start(live_command(
        &world,
        &server,
        Some(&session),
        "read the second file",
        &["--yolo"],
    ));
    live.wait_until("the continuation request", || gate.arrived())
        .await;
    assert_eq!(pairs(&world), 2);
    refuse_session_writes(&world);
    gate.open();
    let finished = live.finish().await;
    allow_writes(&world);
    assert!(
        finished.stderr.contains("failed to save session"),
        "{}",
        finished.all()
    );
    assert_eq!(
        pairs(&world),
        1,
        "the refused turn's pair is gone at exit: {}",
        finished.all()
    );
    let (_, page, _) = resumed_page(&world, &session, &first_handle, 0).await;
    assert!(page.content.contains("row 00001"));
}

/// [AC4, every post-dispatch exit] A provider failure on the continuation and a stdout pipe that
/// closed before the renderer wrote each end `ask` with their own failure, and the turn's
/// unadopted pair is already reclaimed at process exit. The earlier accepted pair survives.
#[tokio::test]
async fn ask_settles_after_provider_and_renderer_failure() {
    const NAME: &str = "ask_settles_after_provider_and_renderer_failure";
    if !landlock(NAME) {
        return;
    }
    let second = fixture_exact(T + 1, "ENDMARK-AC4-FAILURE");
    let overloaded = || {
        Step::Sse(sse(&[(
            "error",
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "PROVIDER-REFUSED-CONTINUATION"}}),
        )]))
    };

    // The provider fails the continuation.
    let (world, session, first_handle, _) =
        world_with_adopted("one.txt", "ENDMARK-AC4-FIRST").await;
    world.write_file("two.txt", &second.file);
    let gate = Gate::default();
    let server = held_continuation(&world, "two.txt", &gate, overloaded());
    let mut live = Live::start(live_command(
        &world,
        &server,
        Some(&session),
        "read the second file",
        &["--yolo"],
    ));
    live.wait_until("the continuation request", || gate.arrived())
        .await;
    assert_eq!(pairs(&world), 2, "a real issued, unadopted pair is held");
    gate.open();
    let finished = live.finish().await;
    finished.assert_failed();
    assert!(
        finished.stderr.contains("PROVIDER-REFUSED-CONTINUATION")
            || finished.stderr.contains("turn failed"),
        "{}",
        finished.all()
    );
    assert_eq!(
        pairs(&world),
        1,
        "the provider-failure exit reclaimed its orphan: {}",
        finished.all()
    );
    let (_, page, _) = resumed_page(&world, &session, &first_handle, 0).await;
    assert!(
        page.content.contains("row 00001"),
        "the earlier accepted pair survived"
    );

    // The stdout pipe closes before the renderer writes the continuation.
    let (world, session, first_handle, _) =
        world_with_adopted("one.txt", "ENDMARK-AC4-FIRST").await;
    world.write_file("two.txt", &second.file);
    let gate = Gate::default();
    let server = held_continuation(
        &world,
        "two.txt",
        &gate,
        text_step("WRITE-TO-A-CLOSED-PIPE"),
    );
    let mut live = Live::start(live_command(
        &world,
        &server,
        Some(&session),
        "read the second file",
        &["--yolo"],
    ));
    live.wait_until("the continuation request", || gate.arrived())
        .await;
    assert_eq!(pairs(&world), 2);
    live.close_stdout().await;
    gate.open();
    let finished = live.finish().await;
    finished.assert_failed();
    assert!(
        finished.stderr.contains("failed to write"),
        "{}",
        finished.all()
    );
    assert_eq!(
        pairs(&world),
        1,
        "the renderer-failure exit reclaimed its orphan: {}",
        finished.all()
    );
    let (_, page, _) = resumed_page(&world, &session, &first_handle, 0).await;
    assert!(
        page.content.contains("row 00001"),
        "the earlier accepted pair survived"
    );
}

/// [AC4, unknown accepted set] When the accepted history's issuances cannot be read, the
/// finalizer reports a visible failure and deletes nothing, neither the adopted control nor the
/// unadopted pair; after the lookup is restored, recovery keeps the authorized adopted page
/// and removes the orphan.
#[tokio::test]
async fn unreadable_accepted_issuances_retain_without_grant() {
    const NAME: &str = "unreadable_accepted_issuances_retain_without_grant";
    if !landlock(NAME) {
        return;
    }
    let second = fixture_exact(T + 1, "ENDMARK-AC4-UNREADABLE");
    let (mut world, session, first_handle, _) =
        world_with_adopted("one.txt", "ENDMARK-AC4-FIRST").await;
    let fault_file = fault(
        &mut world,
        "RUSTAIN_TEST_OFFLOAD_ACCEPTED_READ_FAULT",
        "accepted.fault",
    );
    world.write_file("two.txt", &second.file);
    let gate = Gate::default();
    let server = held_continuation(&world, "two.txt", &gate, text_step("UNREADABLE-DONE"));
    let mut live = Live::start(live_command(
        &world,
        &server,
        Some(&session),
        "read the second file",
        &["--yolo"],
    ));
    live.wait_until("the continuation request", || gate.arrived())
        .await;
    assert_eq!(pairs(&world), 2);
    // Only the accepted-issuance lookup fails; object storage stays accessible. The turn is then
    // interrupted, so the new pair is a genuine orphan whose fate the finalizer cannot judge.
    fs::write(&fault_file, "").unwrap();
    live.interrupt();
    let finished = live.finish().await;
    gate.open();
    finished.assert_failed();
    assert!(
        finished.stderr.contains("tool-output settlement failed"),
        "the failure is visible: {}",
        finished.all()
    );
    assert_eq!(
        pairs(&world),
        2,
        "nothing uncertain was swept: {}",
        finished.all()
    );

    // Restore the lookup: recovery keeps the adopted page and removes the orphan.
    fs::remove_file(&fault_file).unwrap();
    let (_, page, _) = resumed_page(&world, &session, &first_handle, 0).await;
    assert!(
        page.content.contains("row 00001"),
        "the authorized adopted page is intact"
    );
    assert_eq!(pairs(&world), 1, "the orphan is removed by recovery");
}

/// [AC4, inspection failure] The session store cannot even be inspected at the finalizer (a
/// parent directory lost its search permission): that is neither "offload disabled" nor "no
/// store". The command reports the settlement failure on stderr and fails, even in the
/// one-line output mode, and nothing is deleted.
#[tokio::test]
async fn an_uninspectable_store_is_a_visible_settlement_failure_even_with_final_message_only() {
    const NAME: &str = "an_uninspectable_store_is_a_visible_settlement_failure";
    if !landlock(NAME) {
        return;
    }
    let second = fixture_exact(T + 1, "ENDMARK-AC4-UNINSPECTABLE");
    let (world, session, _first, _) = world_with_adopted("one.txt", "ENDMARK-AC4-FIRST").await;
    world.write_file("two.txt", &second.file);
    let gate = Gate::default();
    let server = held_continuation(&world, "two.txt", &gate, text_step("UNINSPECTABLE-DONE"));
    let mut live = Live::start(live_command(
        &world,
        &server,
        Some(&session),
        "read the second file",
        &["--yolo", "--final-message-only"],
    ));
    live.wait_until("the continuation request", || gate.arrived())
        .await;
    assert_eq!(pairs(&world), 2);
    // The directory that holds this workspace's session store loses search permission.
    let versioned = world.store_root().join("v1");
    let hashed: Vec<PathBuf> = fs::read_dir(&versioned)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    for dir in &hashed {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
    }
    gate.open();
    let finished = live.finish().await;
    for dir in &hashed {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    finished.assert_failed();
    assert!(
        finished.stderr.contains("tool-output settlement failed"),
        "the settlement failure is visible: {}",
        finished.all()
    );
    assert_eq!(pairs(&world), 2, "nothing was deleted: {}", finished.all());
}
