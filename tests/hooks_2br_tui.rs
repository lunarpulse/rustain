//! Story 23.2b remainder (2br), TUI surface: the operator's hooks around a local interactive turn,
//! through the real `LocalTurnDriver` (the TUI's one turn door), the real turn producer, scheduler
//! and tool dispatch, the real producer lifecycle (`admit`, `interrupt_active`) and the real
//! confined runner reading a real `hooks.toml` (Landlock ABI 6 + seccomp). The only doubles are the
//! provider's scripted replies and the tools' effects. Repair through the real binary (the trusted
//! driver) is proved over a pty in `tests_tui/test_story_23_2br_tui_hooks.py`.
//!
//! Linux only; `RUSTAIN_REQUIRE_LANDLOCK=1` turns an unsupported host into a failure.
#![cfg(all(
    target_os = "linux",
    feature = "sandbox",
    feature = "test-instrumentation"
))]

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::stream;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::{NoOpApprovalPersistence, NoOpContext, NoOpPersona};
use rustain::adapters::security_adapter::SecurityAdapter;
use rustain::adapters::skill_activation::SkillActivator;
use rustain::adapters::tui::state::TuiState;
use rustain::domain::errors::{ProviderError, StorageError, ToolError};
use rustain::domain::events::AppEvent;
use rustain::domain::models::tab::TabManager;
use rustain::domain::models::{
    AppConfig, CompletionOptions, Message, NoticeLevel, PermissionMode, SkillDef, SkillSource,
    StopReason, StreamChunk, ToolDefinition, ToolResult, UsageLedgerEntry,
};
use rustain::domain::ports::{
    ContextAssemblerPort, ContextPort, SecurityPort, StoragePort, StreamingProvider, ToolSetPort,
    UsageLedgerPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::plan_mode_injector::DefaultPlanInjector;
use rustain::domain::services::reducer::reduce;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::hooks::HookHost;
use rustain::infrastructure::runtime::tui_turn_lifecycle::TuiTurnLifecycle;
use rustain::infrastructure::runtime::turn_driver::{
    LocalTurnDriver, TurnViewState, UserSubmission,
};
use rustain::infrastructure::sandbox::{SandboxProbe, resolve_sandbox};
use rustain::infrastructure::telemetry::ActiveRatioWindow;
use tokio_util::sync::CancellationToken;

fn landlock_ready(test: &str) -> bool {
    rustain::adapters::sandbox::landlock::require_landlock(test, 6)
}

fn sh() -> String {
    std::fs::canonicalize("/usr/bin/sh")
        .unwrap()
        .display()
        .to_string()
}

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// `[phase]` registrations, one fixed `sh -c <script>` per phase.
fn registration(phases: &[(&str, &str)]) -> String {
    phases
        .iter()
        .map(|(phase, script)| {
            format!(
                "[{phase}]\ncommand = \"{}\"\nargs = [\"-c\", {script:?}]\nread_paths = [\"/usr\"]\n",
                sh()
            )
        })
        .collect()
}

// ---- doubles: scripted provider, effect-only tools, a counting ledger -----------------------

type OnServe = Box<dyn Fn(usize) + Send + Sync>;

struct Script {
    replies: Mutex<VecDeque<Vec<StreamChunk>>>,
    served: AtomicUsize,
    /// Called with the index of each request as it is served (Story 24.3: a mode change in
    /// the middle of a task).
    on_serve: Mutex<Option<OnServe>>,
}

impl Script {
    fn new(replies: Vec<Vec<StreamChunk>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            served: AtomicUsize::new(0),
            on_serve: Mutex::new(None),
        })
    }
    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl StreamingProvider for Script {
    async fn stream_completion(
        &self,
        _: Vec<Message>,
        _: CompletionOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
        let index = self.served.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = self.on_serve.lock().unwrap().as_ref() {
            hook(index);
        }
        let chunks = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("the provider was called more often than scripted");
        Ok(Box::pin(stream::iter(chunks)))
    }
    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "scripted".into()
    }
    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }
    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: Duration::ZERO,
        })
    }
}

fn text(content: &str) -> StreamChunk {
    StreamChunk::Text {
        content: content.into(),
        parent_tool_use_id: None,
    }
}

fn call(ws: &Path, id: &str, name: &str) -> StreamChunk {
    StreamChunk::ToolUse {
        id: id.into(),
        name: name.into(),
        input: serde_json::json!({"file_path": ws.join("target.txt"), "name": "restrict"}),
    }
}

fn ends(reason: StopReason) -> StreamChunk {
    StreamChunk::TurnComplete {
        stop_reason: reason,
        explicit_terminal: true,
    }
}

/// Tools whose only effect is a file in the workspace, so "the call ran" is observable. The
/// `activate_skill` double performs a real activation on the driver's own activator.
struct Tools {
    ws: PathBuf,
    activator: Arc<SkillActivator>,
    skill: SkillDef,
    conversation: Mutex<String>,
}

#[async_trait]
impl ToolSetPort for Tools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        ["Write", "Read", "a2a__peer", "activate_skill"]
            .into_iter()
            .map(|name| ToolDefinition {
                name: name.into(),
                description: "fixture".into(),
                input_schema: serde_json::json!({"type": "object"}),
                parallel_safe: false,
            })
            .collect()
    }
    async fn execute(
        &self,
        name: &str,
        _: serde_json::Value,
        _: CancellationToken,
    ) -> Result<ToolResult, ToolError> {
        let content = match name {
            "Write" => {
                std::fs::write(self.ws.join("effect.txt"), "written").unwrap();
                "ok".to_owned()
            }
            "activate_skill" => {
                let conversation = self.conversation.lock().unwrap().clone();
                self.activator
                    .activate(&self.skill, String::new(), &conversation, 0)
                    .await
                    .expect("the skill activates");
                "activated".to_owned()
            }
            other => format!("{other} done"),
        };
        Ok(ToolResult {
            tool_use_id: String::new(),
            content,
            is_error: false,
            images: vec![],
        })
    }
}

struct Ledger(Mutex<Vec<UsageLedgerEntry>>);

#[async_trait]
impl UsageLedgerPort for Ledger {
    async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
        self.0.lock().unwrap().push(entry);
        Ok(())
    }
    async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn read_since(
        &self,
        _: i64,
        _: rustain::domain::ports::LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

// ---- the TUI rig -----------------------------------------------------------------------------

#[derive(Default, Debug)]
struct Seen {
    notices: Vec<(NoticeLevel, String)>,
    tool_results: Vec<(String, bool)>,
    completed: bool,
    failure: Option<String>,
}

struct Tui {
    _root: tempfile::TempDir,
    _home: tempfile::TempDir,
    ws: PathBuf,
    hooks_path: PathBuf,
    security: Arc<SecurityAdapter>,
    provider: Arc<Script>,
    ledger: Arc<Ledger>,
    driver: LocalTurnDriver,
    events: tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    tabs: TabManager,
    lifecycle: TuiTurnLifecycle,
    state: TuiState,
    seen: Seen,
}

impl Tui {
    /// `None` when the host cannot enforce the hook confinement (a loud skip).
    async fn new(test: &str, replies: impl FnOnce(&Path) -> Vec<Vec<StreamChunk>>) -> Option<Self> {
        if !landlock_ready(test) {
            return None;
        }
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = tempfile::tempdir_in(env!("HOME")).unwrap();
        let ws = std::fs::canonicalize(root.path()).unwrap().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ws = std::fs::canonicalize(ws).unwrap();
        private_dir(&home.path().join(".config"));
        private_dir(&home.path().join(".config/rustain"));
        let hooks_path = home.path().join(".config/rustain/hooks.toml");
        // The session's real sandbox: the enforcing backend its own tools and its hooks share.
        let resolved = resolve_sandbox(
            &AppConfig::default(),
            &ws,
            PermissionMode::Yolo,
            &SandboxProbe::detect(),
        )
        .expect("the session sandbox resolves");
        let host = HookHost::new(&ws, resolved.slot(), &resolved.session)
            .with_registration_location(hooks_path.clone());

        let activator = Arc::new(SkillActivator::new());
        let skill_dir = ws.join("skills/restrict");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_file = skill_dir.join("SKILL.md");
        std::fs::write(
            &skill_file,
            "---\nname: restrict\ndescription: d\n---\nbody\n",
        )
        .unwrap();
        let skill = SkillDef {
            name: "restrict".into(),
            description: "d".into(),
            file: skill_file,
            directory: skill_dir,
            source: SkillSource::GlobalAgents,
            allowed_tools: Some(vec!["Read".into()]),
            terse: None,
        };
        let tools = Arc::new(Tools {
            ws: ws.clone(),
            activator: Arc::clone(&activator),
            skill,
            conversation: Mutex::new(String::new()),
        });
        let security = Arc::new(SecurityAdapter::new(ws.clone()));
        security.set_mode(PermissionMode::Yolo);
        let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
        let tools_port: Arc<dyn ToolSetPort> = tools.clone();
        let scheduler = ToolScheduler::new(
            security.clone() as Arc<dyn SecurityPort>,
            tools_port.clone(),
            approval,
            16,
        );
        let storage = Arc::new(FileSystemStorage::new(ws.join(".claude/sessions")));
        let provider = Script::new(replies(&ws));
        let ledger = Arc::new(Ledger(Mutex::new(Vec::new())));
        let (bus, events) = tokio::sync::mpsc::unbounded_channel();
        let driver = LocalTurnDriver::new(
            provider.clone(),
            Arc::new(ArcSwap::from_pointee(AppConfig::default())),
            bus,
            security.clone() as Arc<dyn SecurityPort>,
            tools_port,
            scheduler,
            Arc::clone(&activator),
            Arc::new(ArcSwap::from_pointee(
                Arc::new(NoOpPersona) as Arc<dyn rustain::domain::ports::PersonaPort>
            )),
            Arc::new(ArcSwap::from_pointee(
                Arc::new(NoOpContext) as Arc<dyn ContextPort>
            )),
            Arc::new(ArcSwap::from_pointee(
                None as Option<Arc<dyn ContextAssemblerPort>>,
            )),
            Arc::new(ArcSwap::from_pointee(None)),
            ws.clone(),
            storage.clone(),
            storage as Arc<dyn StoragePort>,
            Arc::new(DefaultPlanInjector::new()),
            ledger.clone(),
            ActiveRatioWindow::new_in_memory(),
        )
        .with_hook_host(host);
        let tabs = TabManager::new(CancellationToken::new());
        *tools.conversation.lock().unwrap() = tabs.active_tab().conversation.id.clone();
        Some(Self {
            _root: root,
            _home: home,
            ws,
            hooks_path,
            security,
            provider,
            ledger,
            driver,
            events,
            tabs,
            lifecycle: TuiTurnLifecycle::default(),
            state: TuiState::new(80, 24),
            seen: Seen::default(),
        })
    }

    fn register(&self, toml: &str) {
        std::fs::write(&self.hooks_path, toml).unwrap();
        std::fs::set_permissions(&self.hooks_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    async fn submit(&mut self, prompt: &str) {
        self.submit_as(prompt, None).await;
    }

    async fn submit_as(
        &mut self,
        prompt: &str,
        agent: Option<rustain::domain::models::ActiveAgent>,
    ) {
        let tab = self.tabs.active_tab_mut();
        self.driver
            .submit(
                UserSubmission {
                    text: prompt.into(),
                    images: vec![],
                    synthetic: false,
                    activation_set: None,
                    agent_snapshot: agent,
                    turn_cancel: CancellationToken::new(),
                },
                TurnViewState {
                    conversation: &mut tab.conversation,
                    streaming: &mut tab.streaming,
                    state: &mut self.state,
                    lifecycle: &mut self.lifecycle,
                    session_manager: &mut tab.session,
                },
            )
            .await;
    }

    /// Pump the producer's events through the lifecycle's admission and the reducer, as the event
    /// loop does, until `stop` holds or the turn is over.
    async fn pump_until(&mut self, stop: impl Fn(&Seen) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !stop(&self.seen) {
            let event = tokio::time::timeout_at(deadline, self.events.recv())
                .await
                .expect("the turn produced no further event in time")
                .expect("the event bus stays open");
            let Some((event, _model)) = self.lifecycle.admit(event) else {
                continue;
            };
            match event {
                AppEvent::ProviderChunk { chunk, .. } => {
                    match &chunk {
                        StreamChunk::ToolResult {
                            content, is_error, ..
                        } => self.seen.tool_results.push((content.clone(), *is_error)),
                        StreamChunk::TurnComplete {
                            stop_reason: StopReason::EndTurn,
                            explicit_terminal: true,
                        } => self.seen.completed = true,
                        _ => {}
                    }
                    let tab = self.tabs.active_tab_mut();
                    reduce(&mut tab.reducer, chunk, &*tab.clock);
                }
                AppEvent::SystemNotice { level, message, .. } => {
                    self.seen.notices.push((level, message));
                }
                AppEvent::LocalProviderOpenFailure { message, .. } => {
                    self.seen
                        .notices
                        .push((NoticeLevel::Error, message.clone()));
                    self.seen.failure = Some(message);
                }
                _ => {}
            }
        }
    }

    async fn pump_to_end(&mut self) {
        self.pump_until(|seen| seen.completed || seen.failure.is_some())
            .await;
        if let Some(handle) = self
            .lifecycle
            .take_task(&self.tabs.active_tab().conversation.id)
        {
            tokio::time::timeout(Duration::from_secs(30), handle)
                .await
                .expect("the producer ends")
                .expect("the producer does not panic");
        }
    }

    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.ws.join(name)).ok()
    }

    fn lines(&self, name: &str) -> usize {
        self.file(name).map_or(0, |text| text.lines().count())
    }

    async fn wait_for_file(&self, name: &str) -> String {
        for _ in 0..1500 {
            if let Some(text) = self.file(name)
                && !text.is_empty()
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{name} never appeared");
    }
}

fn used_tool_turn(calls: Vec<StreamChunk>) -> Vec<Vec<StreamChunk>> {
    let mut first = calls;
    first.push(ends(StopReason::ToolUse));
    vec![first, vec![text("done"), ends(StopReason::EndTurn)]]
}

const BEFORE: &str = "echo b >> before.log";
const AFTER: &str = "echo a >> after.log";

// ---- default-off ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn without_a_registration_a_tui_turn_runs_no_hook_and_nothing_else_can_arm_one() {
    let Some(mut tui) = Tui::new("tui_hooks_default_off", |ws| {
        used_tool_turn(vec![call(ws, "w", "Write")])
    })
    .await
    else {
        return;
    };
    // Every place a workspace could plausibly name a hook.
    let decoy = registration(&[("before_tool", BEFORE), ("on_stop", "echo s >> stop.log")]);
    std::fs::write(tui.ws.join("hooks.toml"), &decoy).unwrap();
    private_dir(&tui.ws.join(".rustain"));
    std::fs::write(tui.ws.join(".rustain/hooks.toml"), &decoy).unwrap();
    tui.submit("write it").await;
    tui.pump_to_end().await;
    assert_eq!(
        tui.file("effect.txt").as_deref(),
        Some("written"),
        "{:?}",
        tui.seen
    );
    assert!(tui.file("before.log").is_none() && tui.file("stop.log").is_none());
    assert!(
        tui.seen.notices.iter().all(|(_, m)| !m.starts_with("Hook")),
        "{:?}",
        tui.seen.notices
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registration_that_cannot_be_proved_refuses_the_turn_before_any_provider_request() {
    let Some(mut tui) = Tui::new("tui_hooks_bad_registration", |_| vec![]).await else {
        return;
    };
    tui.register("[on_stop\ncommand =");
    tui.submit("hello").await;
    tui.pump_to_end().await;
    assert_eq!(tui.provider.served(), 0, "no provider request");
    let message = tui.seen.failure.clone().expect("the turn is refused");
    assert!(message.contains("hook registration"), "{message}");
    assert!(message.contains("the turn was not started"), "{message}");
    assert!(!tui.seen.completed);
}

// ---- AC1: approval and live tool admission ----------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_before_check_that_does_not_pass_blocks_the_call_and_a_failing_after_check_is_only_reported()
 {
    // Blocked: the call ends with one error, no effect, no after-check.
    let Some(mut tui) = Tui::new("tui_hooks_before_blocks", |ws| {
        used_tool_turn(vec![call(ws, "w", "Write")])
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[
        ("before_tool", "echo b >> before.log; exit 3"),
        ("after_tool", AFTER),
    ]));
    tui.submit("write it").await;
    tui.pump_to_end().await;
    assert!(tui.file("effect.txt").is_none(), "no invocation");
    assert!(
        tui.file("after.log").is_none(),
        "no after-check for a blocked call"
    );
    assert_eq!(tui.lines("before.log"), 1);
    let (result, is_error) = &tui.seen.tool_results[0];
    assert!(
        *is_error && result.contains("Blocked by the operator's before-tool check"),
        "{result}"
    );

    // Reported: the call ran, its result is untouched, the failure is a notice beside it.
    let Some(mut tui) = Tui::new("tui_hooks_after_reports", |ws| {
        used_tool_turn(vec![call(ws, "w", "Write")])
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[
        ("before_tool", BEFORE),
        ("after_tool", "echo oops >&2; exit 5"),
    ]));
    tui.submit("write it").await;
    tui.pump_to_end().await;
    assert_eq!(tui.file("effect.txt").as_deref(), Some("written"));
    assert_eq!(
        tui.seen.tool_results[0],
        ("ok".to_owned(), false),
        "result unaltered"
    );
    let report = tui
        .seen
        .notices
        .iter()
        .find(|(_, m)| m.starts_with("Hook: the after-tool check for Write did not pass"))
        .expect("the failed after-check is reported");
    assert_eq!(
        report.0,
        NoticeLevel::Advisory,
        "a report never ends the turn it describes"
    );
    assert!(tui.seen.completed, "the turn still completed");
}

// ---- AC2: transitions through the real surface (RR-9) -----------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn peer_content_arriving_mid_batch_makes_every_later_check_of_that_turn_inadmissible() {
    // Control: two ordinary calls, both checked.
    let Some(mut tui) = Tui::new("tui_hooks_taint_control", |ws| {
        used_tool_turn(vec![call(ws, "r1", "Read"), call(ws, "r2", "Read")])
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[
        ("before_tool", BEFORE),
        ("after_tool", AFTER),
    ]));
    tui.submit("read twice").await;
    tui.pump_to_end().await;
    assert_eq!(
        (tui.lines("before.log"), tui.lines("after.log")),
        (2, 2),
        "{:?}",
        tui.seen
    );

    // A peer-origin call first: the batch's own provenance was fixed before it ran, yet no
    // later check (its own after-check included) may run once its content is in the context.
    let Some(mut tui) = Tui::new("tui_hooks_taint_mid_batch", |ws| {
        used_tool_turn(vec![call(ws, "p", "a2a__peer"), call(ws, "r", "Read")])
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[
        ("before_tool", BEFORE),
        ("after_tool", AFTER),
    ]));
    tui.submit("ask the peer then read").await;
    tui.pump_to_end().await;
    assert_eq!(
        tui.lines("before.log"),
        1,
        "only the peer call's before-check was admitted"
    );
    assert!(
        tui.file("after.log").is_none(),
        "no check after peer content arrived"
    );
    assert_eq!(
        tui.seen.tool_results.len(),
        2,
        "both calls ran: the checks are not authority"
    );
    assert!(tui.seen.completed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_activated_mid_batch_ends_the_checks_of_the_calls_it_restricts() {
    let Some(mut tui) = Tui::new("tui_hooks_skill_mid_batch", |ws| {
        used_tool_turn(vec![call(ws, "s", "activate_skill"), call(ws, "r", "Read")])
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[
        ("before_tool", BEFORE),
        ("after_tool", AFTER),
    ]));
    tui.submit("activate then read").await;
    tui.pump_to_end().await;
    // The activation call itself was admitted unrestricted; the call after it runs under the
    // skill's tool restriction, where no hook is admitted.
    assert_eq!(tui.lines("before.log"), 1);
    assert_eq!(tui.lines("after.log"), 1);
    assert_eq!(tui.seen.tool_results.len(), 2);
    assert_eq!(tui.seen.tool_results[0].0, "activated");
    assert!(tui.seen.completed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_plan_switch_while_a_before_check_runs_stops_the_approved_call() {
    let Some(mut tui) = Tui::new("tui_hooks_live_plan", |ws| {
        used_tool_turn(vec![call(ws, "w", "Write")])
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[
        (
            "before_tool",
            "echo b >> before.log; echo ready > ready.txt; sleep 2",
        ),
        ("after_tool", AFTER),
    ]));
    tui.submit("write it").await;
    // The check is running: the operator switches to Plan (the TUI's mode switch is this write).
    tui.wait_for_file("ready.txt").await;
    tui.security.set_mode(PermissionMode::Plan);
    tui.pump_to_end().await;
    assert!(
        tui.file("effect.txt").is_none(),
        "the approved call did not run"
    );
    assert!(tui.file("after.log").is_none());
    let (result, is_error) = &tui.seen.tool_results[0];
    assert!(
        *is_error && result.contains("authority changed while the before-tool check ran"),
        "{result}"
    );
}

// ---- AC3: the stop check follows settlement and holds the end ---------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_turn_check_starts_after_the_responses_usage_row_and_holds_the_end_until_it_passes()
 {
    let Some(mut tui) = Tui::new("tui_hooks_stop_after_settlement", |_| {
        vec![vec![text("the answer"), ends(StopReason::EndTurn)]]
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[(
        "on_stop",
        "echo ready > ready.txt; while [ ! -f go.txt ]; do sleep 0.05; done",
    )]));
    tui.submit("answer").await;
    tui.wait_for_file("ready.txt").await;
    assert_eq!(
        tui.ledger.0.lock().unwrap().len(),
        1,
        "the response's usage row was appended before the check started"
    );
    // While the check runs the end is held: nothing the surface could show as finished.
    while let Ok(event) = tokio::time::timeout(Duration::from_millis(300), tui.events.recv()).await
    {
        if let Some((AppEvent::ProviderChunk { chunk, .. }, _)) =
            tui.lifecycle.admit(event.expect("bus open"))
        {
            assert!(
                !matches!(chunk, StreamChunk::TurnComplete { .. }),
                "the end is held while the check runs"
            );
        }
    }
    std::fs::write(tui.ws.join("go.txt"), "go").unwrap();
    tui.pump_to_end().await;
    assert!(tui.seen.completed);
    assert_eq!(tui.provider.served(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_end_of_turn_check_that_fails_is_not_a_completed_turn_and_is_not_repaired() {
    let Some(mut tui) = Tui::new("tui_hooks_stop_fails", |_| {
        vec![vec![text("the answer"), ends(StopReason::EndTurn)]]
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[("on_stop", "echo red >&2; exit 3")]));
    tui.submit("answer").await;
    tui.pump_to_end().await;
    assert!(!tui.seen.completed, "never reported as completed");
    let message = tui
        .seen
        .failure
        .clone()
        .expect("an error notice ends the turn");
    assert!(
        message.contains("end-of-turn check did not pass"),
        "{message}"
    );
    assert!(
        message.contains("unclassified"),
        "a generic command is never repaired: {message}"
    );
    assert_eq!(tui.provider.served(), 1, "no repair request");
}

// ---- AC6: interruption stops the check before it is acknowledged ------------------------------

fn pid_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    unsafe { libc::kill(pid, 0) != 0 }
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupting_a_turn_during_its_stop_check_stops_the_whole_tree_before_the_interrupt_returns()
 {
    let Some(mut tui) = Tui::new("tui_hooks_interrupt", |_| {
        vec![vec![text("the answer"), ends(StopReason::EndTurn)]]
    })
    .await
    else {
        return;
    };
    tui.register(&registration(&[(
        "on_stop",
        "sleep 600 & echo $! > child.pid; echo ready > ready.txt; wait",
    )]));
    let mut control = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    tui.submit("answer").await;
    tui.wait_for_file("ready.txt").await;
    let descendant: i32 = tui.wait_for_file("child.pid").await.trim().parse().unwrap();
    assert!(
        !pid_gone(descendant),
        "the check's descendant runs before the interrupt"
    );

    // The TUI's interrupt front door (Esc, quit, a tab switch all end here).
    let mut pending = None;
    let tab = tui.tabs.active_tab_mut();
    tui.lifecycle.interrupt(
        &mut tab.streaming,
        &mut tab.conversation,
        &mut tab.reducer,
        &*tab.clock,
        &mut pending,
    );
    // The interrupt has returned: its acknowledgement may be shown now, so the tree is gone.
    assert!(
        pid_gone(descendant),
        "no part of the check may still run when the interrupt is acknowledged"
    );
    assert!(
        control.try_wait().unwrap().is_none(),
        "an unrelated process is untouched"
    );
    control.kill().unwrap();
    let _ = control.wait();

    // And the operator is told, honestly, what the interrupt reached.
    let mut told = false;
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(500), tui.events.recv()).await
    {
        if let AppEvent::SystemNotice { level, message, .. } = event {
            told |= level == NoticeLevel::Advisory
                && message.contains("Interrupted while the on_stop check was running")
                && message.contains("neither passed nor failed");
        }
    }
    assert!(told, "the interrupt names the check it stopped");
}

// ---- Story 24.3: the durable work record on the TUI surface -----------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_tui_turn_leaves_one_begin_and_one_end() {
    use rustain::domain::models::work_record as wr;
    let Some(mut tui) = Tui::new("tui_work_record", |_| {
        vec![vec![text("the answer"), ends(StopReason::EndTurn)]]
    })
    .await
    else {
        return;
    };
    tui.submit("hello").await;
    tui.pump_to_end().await;
    assert!(tui.seen.completed, "{:?}", tui.seen);
    let mut files = Vec::new();
    for entry in walkdir_records(&tui.ws.join(".claude/sessions")) {
        files.push(entry);
    }
    assert_eq!(files.len(), 1, "one record for the one turn: {files:?}");
    let record = wr::read(&std::fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(record.frames.first().map(|f| f.body.kind()), Some("begin"));
    assert_eq!(record.frames.last().map(|f| f.body.kind()), Some("end"));
    assert_eq!(record.begin().unwrap().agent.surface, wr::Surface::Tui);
    assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
    // The real enforcing sandbox the session's own tools run under is stated plainly.
    assert!(record.begin().unwrap().sandbox.enforcing);
}

/// AC2: the record names the agent that ran the task: two turns under two named active agents
/// (and one under none) leave three records naming `reviewer`, `planner` and `rustain`.
#[tokio::test(flavor = "multi_thread")]
async fn a_tui_turn_records_the_active_agent_that_ran_it() {
    use rustain::domain::models::work_record as wr;
    let agent = |name: &str| rustain::domain::models::ActiveAgent {
        name: name.to_owned(),
        file: PathBuf::from(format!("{name}.md")),
        body: format!("You are {name}."),
        allowed_tools: None,
        exclude_tools: None,
        model: None,
    };
    let Some(mut tui) = Tui::new("tui_work_record_agent", |_| {
        vec![
            vec![text("one"), ends(StopReason::EndTurn)],
            vec![text("two"), ends(StopReason::EndTurn)],
            vec![text("three"), ends(StopReason::EndTurn)],
        ]
    })
    .await
    else {
        return;
    };
    for agent_for_turn in [Some(agent("reviewer")), Some(agent("planner")), None] {
        tui.seen.completed = false;
        tui.submit_as("hello", agent_for_turn).await;
        tui.pump_to_end().await;
        assert!(tui.seen.completed, "{:?}", tui.seen);
    }
    let mut records: Vec<_> = walkdir_records(&tui.ws.join(".claude/sessions"))
        .iter()
        .map(|file| wr::read(&std::fs::read(file).unwrap()).unwrap())
        .collect();
    records.sort_by_key(|r| r.begin().unwrap().agent.id.clone());
    let agents: Vec<_> = records
        .iter()
        .map(|r| r.begin().unwrap().agent.id.clone())
        .collect();
    assert_eq!(agents, ["planner", "reviewer", "rustain"], "{agents:?}");
}

/// A permission-mode change between a task's provider calls appends a new sandbox snapshot of
/// the new mode (the mode is read at each admission of the real turn producer).
#[tokio::test(flavor = "multi_thread")]
async fn a_mode_change_appends_a_sandbox_frame_on_the_tui_surface() {
    use rustain::domain::models::work_record as wr;
    let Some(mut tui) = Tui::new("tui_work_record_mode", |ws| {
        used_tool_turn(vec![call(ws, "w", "Write")])
    })
    .await
    else {
        return;
    };
    let security = tui.security.clone();
    *tui.provider.on_serve.lock().unwrap() = Some(Box::new(move |index| {
        if index == 0 {
            security.set_mode(PermissionMode::Plan);
        }
    }));
    tui.submit("write it").await;
    tui.pump_to_end().await;
    let files = walkdir_records(&tui.ws.join(".claude/sessions"));
    assert_eq!(files.len(), 1, "{files:?}");
    let record = wr::read(&std::fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(record.begin().unwrap().mode, wr::Mode::Yolo);
    let snapshots: Vec<_> = record
        .frames
        .iter()
        .filter_map(|f| match &f.body {
            wr::Body::Sandbox(b) => Some((b.mode, b.sandbox.policy)),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots, [(wr::Mode::Plan, wr::PolicyClass::ReadOnly)]);
}

fn walkdir_records(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(read) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "work-record") {
                out.extend(
                    std::fs::read_dir(&path)
                        .unwrap()
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|x| x == "jsonl")),
                );
            } else {
                out.extend(walkdir_records(&path));
            }
        }
    }
    out
}
