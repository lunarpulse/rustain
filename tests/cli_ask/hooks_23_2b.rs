//! Story 23.2b: the end-of-turn gate and its one repair, through the real `run_ask_core` turn
//! over a real `FileSystemStorage`. The hook runner is a port double with scripted settled
//! outcomes (the confined runner and the real binary are proved in `tests/hooks_23_2.rs`);
//! everything on the consuming side is production: the shared `run_turn`, the usage ledger
//! boundary, the history owner's staged fold and acknowledgement, the session store and the
//! reload.

use std::collections::VecDeque;
use std::io::Cursor;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::{NoOpApprovalPersistence, NoOpToolSet};
use rustain::domain::errors::StorageError;
use rustain::domain::models::hooks::{
    HookAdmission, HookEvidence, HookFailure, HookOutcome, HookPhase, HookRequest,
};
use rustain::domain::models::{
    CompletionOptions, Conversation, FileOperation, Message, MessageRole, PathAccessType,
    PermissionMode, StopReason, StreamChunk, UsageLedgerEntry,
};
use rustain::domain::ports::{
    HookRunner, HookUnsettled, SecurityPort, StoragePort, StreamingProvider, UsageLedgerPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::composition::CliCore;
use tempfile::TempDir;

use super::d24_session_store::store_in;
use super::{default_config, make_opts};

/// Answers each call with the next scripted text and records the messages it was sent.
struct Replies {
    texts: Vec<StreamChunk>,
    served: AtomicUsize,
    seen: Mutex<Vec<Vec<Message>>>,
    /// The stop reason of the first call, then of every later call.
    stop: StopReason,
    later_stop: StopReason,
}

impl Replies {
    fn new(texts: &[&str]) -> Arc<Self> {
        Self::ending(texts, StopReason::EndTurn)
    }

    fn ending(texts: &[&str], stop: StopReason) -> Arc<Self> {
        Arc::new(Self {
            texts: texts
                .iter()
                .map(|text| StreamChunk::Text {
                    content: (*text).to_owned(),
                    parent_tool_use_id: None,
                })
                .collect(),
            served: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            later_stop: stop.clone(),
            stop,
        })
    }

    /// A first call that ends normally and later calls that end with `later`.
    fn then_ending(texts: &[&str], later: StopReason) -> Arc<Self> {
        let mut replies = Self::ending(texts, StopReason::EndTurn);
        Arc::get_mut(&mut replies).unwrap().later_stop = later;
        replies
    }

    fn calls(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl StreamingProvider for Replies {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<
        futures::stream::BoxStream<'static, StreamChunk>,
        rustain::domain::errors::ProviderError,
    > {
        let n = self.served.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(messages);
        let text = self
            .texts
            .get(n)
            .cloned()
            .expect("the provider was called more often than scripted");
        Ok(Box::pin(stream::iter(vec![
            text,
            StreamChunk::TurnComplete {
                stop_reason: if n == 0 {
                    self.stop.clone()
                } else {
                    self.later_stop.clone()
                },
                explicit_terminal: true,
            },
        ])))
    }
    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "mock-replies".into()
    }
    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }
    async fn health_check(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, rustain::domain::errors::ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

/// Settled outcomes for the stop gate, in order, with a side effect at each run.
struct Gate {
    outcomes: Mutex<VecDeque<HookOutcome>>,
    runs: AtomicUsize,
    during: Box<dyn Fn(usize) + Send + Sync>,
    /// What the live admission said at each run.
    admitted: Mutex<Vec<HookAdmission>>,
}

impl Gate {
    fn new(outcomes: Vec<HookOutcome>) -> Arc<Self> {
        Self::acting(outcomes, |_| {})
    }

    fn acting(
        outcomes: Vec<HookOutcome>,
        during: impl Fn(usize) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into()),
            runs: AtomicUsize::new(0),
            during: Box::new(during),
            admitted: Mutex::new(Vec::new()),
        })
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl HookRunner for Gate {
    fn is_registered(&self, phase: HookPhase) -> bool {
        phase == HookPhase::OnStop
    }
    async fn run(&self, request: HookRequest) -> HookOutcome {
        let n = self.runs.fetch_add(1, Ordering::SeqCst);
        // As the real runner does, read the live admission at the spawn instant.
        let admission = (request.admission)();
        self.admitted.lock().unwrap().push(admission);
        if let HookAdmission::Ineligible(why) = admission {
            return HookOutcome::NotApplicable(why);
        }
        (self.during)(n);
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(HookOutcome::Passed)
    }
    async fn stop_and_join(&self) -> Result<(), HookUnsettled> {
        Ok(())
    }
}

fn failed(stdout: &str) -> HookOutcome {
    HookOutcome::QualityFailed(HookEvidence {
        stdout: stdout.into(),
        stderr: String::new(),
        truncated: false,
    })
}

/// A security double with a live mode.
struct Mode(Mutex<PermissionMode>);

#[async_trait]
impl SecurityPort for Mode {
    fn current_mode(&self) -> PermissionMode {
        *self.0.lock().unwrap()
    }
    fn check_blocklist(&self, _: &str) -> Result<(), rustain::domain::errors::PermissionError> {
        Ok(())
    }
    fn check_workspace_access(
        &self,
        _: &std::path::Path,
        _: FileOperation,
    ) -> Result<PathAccessType, rustain::domain::errors::PermissionError> {
        Ok(PathAccessType::Workspace)
    }
    fn set_mode(&self, mode: PermissionMode) {
        *self.0.lock().unwrap() = mode;
    }
}

/// A ledger that records appends and can refuse them.
struct Ledger {
    rows: Mutex<Vec<UsageLedgerEntry>>,
    refuse: bool,
}

#[async_trait]
impl UsageLedgerPort for Ledger {
    async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
        if self.refuse {
            return Err(StorageError::NotSupported("ledger refused".into()));
        }
        self.rows.lock().unwrap().push(entry);
        Ok(())
    }
    async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.rows.lock().unwrap().clone())
    }
    async fn read_since(
        &self,
        _: i64,
        _: rustain::domain::ports::LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(self.rows.lock().unwrap().clone())
    }
}

struct Run {
    exit: ExitCode,
    stdout: String,
    stderr: String,
}

struct Rig {
    dir: TempDir,
    store: Arc<FileSystemStorage>,
    security: Arc<Mode>,
    ledger: Arc<Ledger>,
}

impl Rig {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let store = store_in(&dir);
        Self {
            dir,
            store,
            security: Arc::new(Mode(Mutex::new(PermissionMode::Normal))),
            ledger: Arc::new(Ledger {
                rows: Mutex::new(vec![]),
                refuse: false,
            }),
        }
    }

    fn sessions(&self) -> std::path::PathBuf {
        self.dir.path().join(".claude").join("sessions")
    }

    async fn ask(
        &self,
        provider: Arc<Replies>,
        gate: Arc<Gate>,
        mut opts: rustain::adapters::cli::ask::AskOpts,
    ) -> Run {
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let security: Arc<dyn SecurityPort> = self.security.clone();
        let tools: Arc<dyn rustain::domain::ports::ToolSetPort> = Arc::new(NoOpToolSet);
        let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
        let tool_scheduler =
            ToolScheduler::new(security.clone(), tools.clone(), approval.clone(), 16);
        let storage: Arc<dyn StoragePort> = self.store.clone();
        let core = CliCore {
            provider: provider.clone(),
            security,
            tools,
            tool_scheduler,
            approval,
            storage,
            event_tx,
            event_rx,
            ledger: self.ledger.clone(),
            persona: Arc::new(rustain::adapters::noop::NoOpPersona),
        };
        opts.dry_run = false;
        let config = default_config();
        let (mut out, mut err) = (Cursor::new(Vec::new()), Cursor::new(Vec::new()));
        let exit = rustain::adapters::cli::ask::run_ask_core_hooked(
            provider,
            core,
            opts,
            &config,
            self.dir.path(),
            &mut out,
            &mut err,
            Some(gate),
        )
        .await;
        Run {
            exit,
            stdout: String::from_utf8(out.into_inner()).unwrap(),
            stderr: String::from_utf8(err.into_inner()).unwrap(),
        }
    }

    async fn only_conversation(&self) -> Conversation {
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(self.sessions()).unwrap().flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Some(id) = name.strip_suffix(".session.json")
            {
                ids.push(id.to_owned());
            }
        }
        assert_eq!(ids.len(), 1, "one session file: {ids:?}");
        self.store
            .load_conversation(&ids[0])
            .await
            .unwrap()
            .unwrap()
    }
}

fn texts(messages: &[Message]) -> Vec<(MessageRole, String)> {
    messages
        .iter()
        .map(|m| (m.role, m.content.clone()))
        .collect()
}

#[tokio::test]
async fn a_failed_assertion_buys_one_repair_after_the_fold_is_durable_and_reload_agrees() {
    let rig = Rig::new();
    let provider = Replies::new(&["wrong answer", "repaired answer"]);
    let gate = Gate::new(vec![
        failed("price-jq: the transform produced 5"),
        HookOutcome::Passed,
    ]);
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("do the thing"))
        .await;
    assert_eq!(run.exit, ExitCode::SUCCESS, "{}", run.stderr);
    assert_eq!(provider.calls(), 2, "exactly one repair request");
    assert_eq!(gate.runs(), 2, "the repaired end is checked again");

    // The repair request carries the original request, the first response and the labelled,
    // untrusted feedback as a *separate* user entry, in that order.
    let second = texts(&provider.seen.lock().unwrap()[1]);
    let tail: Vec<_> = second.iter().rev().take(3).rev().collect();
    assert_eq!(tail[0].0, MessageRole::User);
    assert!(tail[0].1.contains("do the thing"));
    assert_eq!(
        (&tail[1].0, tail[1].1.as_str()),
        (&MessageRole::Assistant, "wrong answer")
    );
    assert_eq!(tail[2].0, MessageRole::User);
    assert!(
        tail[2]
            .1
            .contains("[Untrusted output of the operator's end-of-turn check]")
    );
    assert!(tail[2].1.contains("the transform produced 5"));
    assert!(tail[2].1.len() <= 8 * 1024);

    // Reload from the store gives the same model-facing sequence, once each.
    let saved = rig.only_conversation().await;
    let rows: Vec<_> = saved
        .messages
        .iter()
        .map(|m| (m.role, m.content.clone(), m.synthetic))
        .collect();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(
        (&rows[1].0, rows[1].1.as_str()),
        (&MessageRole::Assistant, "wrong answer")
    );
    assert_eq!(rows[2].0, MessageRole::User);
    assert!(
        rows[2]
            .1
            .contains("[Untrusted output of the operator's end-of-turn check]")
    );
    assert!(rows[2].2, "marked synthetic: never typed by the user");
    assert_eq!(
        (&rows[3].0, rows[3].1.as_str()),
        (&MessageRole::Assistant, "repaired answer")
    );
    let rebuilt = rustain::domain::services::message_builder::build_api_messages(&saved);
    let rebuilt: Vec<_> = texts(&rebuilt);
    assert_eq!(
        &rebuilt[rebuilt.len() - 4..],
        &[
            second[second.len() - 3].clone(),
            second[second.len() - 2].clone(),
            second[second.len() - 1].clone(),
            (MessageRole::Assistant, "repaired answer".to_owned()),
        ],
        "reload reproduces what the provider was sent"
    );
}

#[tokio::test]
async fn a_second_failed_assertion_is_terminal_and_a_repair_is_never_repeated() {
    let rig = Rig::new();
    let provider = Replies::new(&["first", "second"]);
    let gate = Gate::new(vec![failed("still 5"), failed("still 5")]);
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("q"))
        .await;
    assert_ne!(run.exit, ExitCode::SUCCESS);
    assert_eq!(provider.calls(), 2, "one repair, then stop");
    assert_eq!(gate.runs(), 2);
    assert!(
        run.stderr.contains("end-of-turn check did not pass"),
        "{}",
        run.stderr
    );
}

#[tokio::test]
async fn only_a_trusted_failed_assertion_is_a_repair_candidate() {
    for outcome in [
        HookOutcome::InfrastructureFailed(HookFailure::UnclassifiedExit {
            code: 2,
            diagnostic: "x".into(),
        }),
        HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded),
        HookOutcome::Refused(rustain::domain::models::hooks::HookRefusal::ExecutableChanged),
        HookOutcome::Cancelled,
    ] {
        let rig = Rig::new();
        let provider = Replies::new(&["first", "never asked"]);
        let gate = Gate::new(vec![outcome.clone()]);
        let run = rig.ask(provider.clone(), gate, make_opts("q")).await;
        assert_ne!(run.exit, ExitCode::SUCCESS, "{outcome:?}");
        assert_eq!(provider.calls(), 1, "{outcome:?}: no repair request");
        assert!(
            run.stderr.contains("did not pass"),
            "{outcome:?}: {}",
            run.stderr
        );
    }
}

#[tokio::test]
async fn a_pass_releases_the_original_end_once_and_no_hook_changes_nothing() {
    let rig = Rig::new();
    let provider = Replies::new(&["the answer"]);
    let gate = Gate::new(vec![HookOutcome::Passed]);
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("q"))
        .await;
    assert_eq!(run.exit, ExitCode::SUCCESS);
    assert_eq!((provider.calls(), gate.runs()), (1, 1));
    assert!(run.stdout.contains("the answer"));
    let saved = rig.only_conversation().await;
    assert_eq!(saved.messages.len(), 2);
}

#[tokio::test]
async fn a_failed_save_withholds_the_repair_request_and_leaves_no_partial_pair() {
    let rig = Rig::new();
    let provider = Replies::new(&["first", "never"]);
    let sessions = rig.sessions();
    // The check's own settlement is the last thing before the fold: the store becomes
    // unwritable exactly then, so the durable fold cannot succeed.
    let gate = Gate::acting(vec![failed("assertion failed")], move |_| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o500)).unwrap();
    });
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("q"))
        .await;
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(rig.sessions(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_ne!(run.exit, ExitCode::SUCCESS);
    assert_eq!(
        provider.calls(),
        1,
        "no provider request without a durable fold"
    );
    assert!(
        run.stderr.contains("repair could not proceed"),
        "{}",
        run.stderr
    );
    // Nothing partial in memory or on disk: the stored session is the pre-turn state.
    let saved = rig.only_conversation().await;
    assert!(
        saved
            .messages
            .iter()
            .all(|m| m.content != "first" && !m.synthetic),
        "no assistant/feedback pair was persisted"
    );
}

#[tokio::test]
async fn entering_plan_mode_while_the_fold_was_saved_precludes_the_repair_request() {
    let rig = Rig::new();
    let provider = Replies::new(&["first", "never"]);
    let security = Arc::clone(&rig.security);
    let gate = Gate::acting(vec![failed("assertion failed")], move |_| {
        // The operator enters Plan mode while the check settles and the fold is saved.
        security.set_mode(PermissionMode::Plan);
    });
    let run = rig.ask(provider.clone(), gate, make_opts("q")).await;
    assert_ne!(run.exit, ExitCode::SUCCESS);
    assert_eq!(
        provider.calls(),
        1,
        "the durable fold does not revive the grant"
    );
    // The fold itself was saved (a successful save followed by lost authority is not a
    // failed save): the history holds the pair.
    let saved = rig.only_conversation().await;
    assert!(
        saved.messages.iter().any(|m| m.synthetic),
        "the fold is durable"
    );
}

#[tokio::test]
async fn the_repair_is_another_charged_request_under_the_original_limits() {
    let rig = Rig::new();
    let provider = Replies::new(&["first", "never"]);
    let gate = Gate::new(vec![failed("assertion failed")]);
    let mut opts = make_opts("q");
    opts.limits.max_turns = std::num::NonZeroU64::new(1);
    let run = rig.ask(provider.clone(), gate.clone(), opts).await;
    assert_ne!(run.exit, ExitCode::SUCCESS);
    assert_eq!(
        provider.calls(),
        1,
        "max_turns = 1 admits no repair request"
    );
    assert!(
        run.stderr.contains("max_turns") || run.stderr.contains("Ask stopped"),
        "{}",
        run.stderr
    );
    assert_eq!(
        rig.ledger.rows.lock().unwrap().len(),
        1,
        "one settled call, no more"
    );

    // Control: with room for the repair, two settled calls are accounted, once each.
    let rig = Rig::new();
    let provider = Replies::new(&["first", "second"]);
    let gate = Gate::new(vec![failed("assertion failed"), HookOutcome::Passed]);
    let mut opts = make_opts("q");
    opts.limits.max_turns = std::num::NonZeroU64::new(2);
    let run = rig.ask(provider.clone(), gate, opts).await;
    assert_eq!(run.exit, ExitCode::SUCCESS, "{}", run.stderr);
    assert_eq!(rig.ledger.rows.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn the_check_starts_only_after_the_calls_usage_is_settled_and_never_if_that_failed() {
    let rig = Rig::new();
    let provider = Replies::new(&["first"]);
    let ledger = Arc::clone(&rig.ledger);
    let gate = Gate::acting(vec![HookOutcome::Passed], move |_| {
        assert_eq!(
            ledger.rows.lock().unwrap().len(),
            1,
            "the stop check must not start before the response's usage is settled"
        );
    });
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("q"))
        .await;
    assert_eq!(run.exit, ExitCode::SUCCESS);
    assert_eq!(gate.runs(), 1);

    // A required ledger append that fails: no stop spawn, no repair, no success, even though
    // the check would have passed.
    let mut rig = Rig::new();
    rig.ledger = Arc::new(Ledger {
        rows: Mutex::new(vec![]),
        refuse: true,
    });
    let provider = Replies::new(&["first"]);
    let gate = Gate::new(vec![HookOutcome::Passed]);
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("q"))
        .await;
    assert_ne!(run.exit, ExitCode::SUCCESS, "{}", run.stdout);
    assert_eq!(gate.runs(), 0, "no check runs on an unsettled call");
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn a_stop_that_is_not_a_genuine_end_runs_no_check() {
    let rig = Rig::new();
    let provider = Replies::ending(&["cut off"], StopReason::MaxTokens);
    let gate = Gate::new(vec![failed("would fail")]);
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("q"))
        .await;
    assert_eq!(gate.runs(), 0, "MaxTokens is not a genuine end of turn");
    assert_eq!(
        run.exit,
        ExitCode::SUCCESS,
        "its outcome is preserved: {}",
        run.stderr
    );
}

#[tokio::test]
async fn a_plan_mode_turn_hands_the_runner_an_ineligible_admission_and_ends_as_usual() {
    let rig = Rig::new();
    rig.security.set_mode(PermissionMode::Plan);
    let provider = Replies::new(&["plan answer"]);
    // A check that would fail an eligible turn: Plan mode is neither a refusal nor a pass.
    let gate = Gate::new(vec![failed("would fail")]);
    let run = rig
        .ask(provider.clone(), gate.clone(), make_opts("q"))
        .await;
    assert_eq!(
        gate.admitted.lock().unwrap().as_slice(),
        [HookAdmission::Ineligible(
            rustain::domain::models::hooks::HookIneligible::PlanMode
        )]
    );
    assert_eq!(run.exit, ExitCode::SUCCESS, "{}", run.stderr);
    assert!(run.stdout.contains("plan answer"));
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn a_repair_that_does_not_end_cleanly_and_a_bare_cancelled_are_never_success() {
    // After a failed assertion the repaired response is cut off by the token limit: no genuine
    // end was checked, so the turn is not reported as completed (the first check failed).
    for later in [StopReason::MaxTokens, StopReason::Cancelled] {
        let rig = Rig::new();
        let provider = Replies::then_ending(&["first", "cut off"], later.clone());
        let gate = Gate::new(vec![failed("assertion failed")]);
        let run = rig
            .ask(provider.clone(), gate.clone(), make_opts("q"))
            .await;
        assert_ne!(run.exit, ExitCode::SUCCESS, "{later:?}: {}", run.stdout);
        assert_eq!(provider.calls(), 2, "{later:?}");
        assert_eq!(
            gate.runs(),
            1,
            "{later:?}: only the genuine first end was checked"
        );
    }
    // Under a hook runner even the initial stream's bare `Cancelled` is one non-success.
    let rig = Rig::new();
    let provider = Replies::ending(&["partial"], StopReason::Cancelled);
    let gate = Gate::new(vec![]);
    let run = rig.ask(provider, gate.clone(), make_opts("q")).await;
    assert_ne!(run.exit, ExitCode::SUCCESS, "{}", run.stdout);
    assert_eq!(gate.runs(), 0);
}

#[tokio::test]
async fn an_empty_first_response_is_neither_sent_nor_reloaded_as_an_empty_assistant_message() {
    let rig = Rig::new();
    let provider = Replies::new(&["", "repaired"]);
    let gate = Gate::new(vec![failed("assertion failed"), HookOutcome::Passed]);
    let run = rig.ask(provider.clone(), gate, make_opts("q")).await;
    assert_eq!(run.exit, ExitCode::SUCCESS, "{}", run.stderr);
    let second = texts(&provider.seen.lock().unwrap()[1]);
    assert!(
        second
            .iter()
            .all(|(role, content)| *role != MessageRole::Assistant || !content.is_empty()),
        "no empty assistant message goes to the provider: {second:?}"
    );
    assert_eq!(second.len(), 2, "prompt then feedback: {second:?}");
    let saved = rig.only_conversation().await;
    let rebuilt = texts(&rustain::domain::services::message_builder::build_api_messages(&saved));
    assert_eq!(
        &rebuilt[..2],
        &second[..],
        "reload drops it exactly as the live history did"
    );
}

#[tokio::test]
async fn after_a_repair_only_an_explicit_pass_releases_the_end() {
    // Peer taint from a repair-time fetch makes the check inapplicable: that is not a pass.
    let rig = Rig::new();
    let provider = Replies::new(&["first", "second"]);
    let gate = Gate::new(vec![
        failed("assertion failed"),
        HookOutcome::NotApplicable(rustain::domain::models::hooks::HookIneligible::PeerTainted),
    ]);
    let run = rig.ask(provider.clone(), gate, make_opts("q")).await;
    assert_ne!(run.exit, ExitCode::SUCCESS, "{}", run.stdout);
    assert_eq!(provider.calls(), 2);
}
