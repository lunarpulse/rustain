//! The recorder of one task's durable work record (Story 24.3, ADR-24-3-01).
//!
//! A host scopes a [`WorkScope`] around a turn ([`with_work_record`]); `run_turn_recorded` turns
//! it into one [`TaskRecorder`] per admitted turn, writes `begin` before the first provider
//! request and `end` when the task settles, and every other frame in between is fed by the
//! seams that already see the fact: the per-call settlement (cost, model), the hook wrapper, the
//! tool scheduler (decisions), the ask limits and the delegated child's settlement.
//!
//! A failed write never aborts or alters the turn: one error notice per session, and `end` names
//! the gap if it can still be written (owner-accepted fail-open, ADR §8).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use rand_core::{OsRng, RngCore};
use tokio::sync::mpsc;

use crate::domain::events::AppEvent;
use crate::domain::models::hooks::{
    HookFailure, HookIneligible, HookOutcome, HookPhase, HookRefusal,
};
use crate::domain::models::pricing::PricingConfig;
use crate::domain::models::work_record as wr;
use crate::domain::models::{
    ApprovalOutcome, CapabilityToken, NoticeLevel, PermissionMode, PermissionResolution,
    SandboxSession, StopReason, StreamChunk, ToolRisk, UsageLedgerEntry, UsageProvenance,
};
use crate::domain::ports::{
    ChildSettlement, TaskSink, UsageLedgerPort, WorkEvents, WorkRecordError, WorkRecordPort,
};
use crate::domain::services::authority_ledger::{AuthorityLedger, ConservationSnapshot};
use crate::domain::services::cost_calculator::cost_for_entry;

/// The authority a task runs under, when its host has one: the grant and the ledger that tracks
/// its consumption.
#[derive(Clone)]
pub struct AuthorityBinding {
    pub ledger: Arc<AuthorityLedger>,
    pub token: CapabilityToken,
}

/// What a host scopes around a turn so its task can be recorded.
#[derive(Clone)]
pub struct WorkScope {
    pub surface: wr::Surface,
    pub agent_id: String,
    pub parent_task: Option<wr::H16>,
    /// `false` when an operator layer turned recording off.
    pub enabled: bool,
    pub sandbox: Arc<SandboxSession>,
    pub workspace: PathBuf,
    pub pricing: Arc<HashMap<String, PricingConfig>>,
    pub authority: Option<AuthorityBinding>,
}

impl WorkScope {
    /// The scope of a turn on `surface`: recording follows the operator's `[work_record]`
    /// setting, prices come from the configured catalogue, and the workspace is canonical.
    pub fn new(
        surface: wr::Surface,
        sandbox: Arc<SandboxSession>,
        workspace: &std::path::Path,
        config: &crate::domain::models::AppConfig,
    ) -> Self {
        Self {
            surface,
            agent_id: "rustain".to_owned(),
            parent_task: None,
            enabled: config.work_record.enabled,
            sandbox,
            workspace: std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf()),
            pricing: Arc::new(config.pricing.clone()),
            authority: None,
        }
    }

    /// The scope of a turn run by the named active agent (`None` keeps the default agent).
    #[must_use]
    pub fn with_agent(mut self, name: Option<&str>) -> Self {
        if let Some(name) = name {
            self.agent_id = wr::bounded(name, wr::AGENT_ID_MAX);
        }
        self
    }
}

tokio::task_local! {
    /// The host's record scope for the one turn scoped around it.
    pub static WORK_SCOPE: Arc<WorkScope>;
}

/// Run one turn with `scope` as its record scope (`None`: the turn is not recorded).
pub async fn with_work_record<F: Future>(scope: Option<WorkScope>, turn: F) -> F::Output {
    match scope {
        Some(scope) => WORK_SCOPE.scope(Arc::new(scope), turn).await,
        None => turn.await,
    }
}

/// Sessions that already raised their one record-failure notice.
static NOTIFIED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Fingerprints of the ledger rows tasks of this process claimed, per session (bounded).
static CLAIMS: std::sync::LazyLock<Mutex<HashMap<String, Vec<String>>>> =
    std::sync::LazyLock::new(Default::default);
const CLAIMS_PER_SESSION: usize = 4096;
/// Tasks of a session that are recording right now.
static OPEN_TASKS: std::sync::LazyLock<Mutex<HashMap<String, usize>>> =
    std::sync::LazyLock::new(Default::default);

/// Claims of ledger rows still held for `session` (a test seam for the claims lifecycle).
#[cfg(test)]
pub(crate) fn claims_held(session: &str) -> usize {
    CLAIMS.lock().get(session).map_or(0, Vec::len)
}

/// Sessions whose finishing worker (sync, cut, notice) is still running, by count.
static SETTLING: std::sync::LazyLock<Mutex<HashMap<String, usize>>> =
    std::sync::LazyLock::new(Default::default);

/// Held by the blocking worker that makes an appended `end` durable or cuts it off.
struct SettleToken(String);

impl SettleToken {
    fn take(session: &str) -> Self {
        *SETTLING.lock().entry(session.to_owned()).or_insert(0) += 1;
        Self(session.to_owned())
    }
}

impl Drop for SettleToken {
    fn drop(&mut self) {
        let mut settling = SETTLING.lock();
        if let Some(n) = settling.get_mut(&self.0) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                settling.remove(&self.0);
            }
        }
    }
}

/// Wait until no finishing worker of `session` is still making its `end` durable or cutting it
/// off. The owner of an interrupt calls this between joining the aborted turn and publishing its
/// own terminal, so no observer sees the record mid-sync. Immediate when nothing is settling
/// (recording off, or already settled).
pub async fn settle_records(session: &str) {
    while SETTLING.lock().contains_key(session) {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

/// One task of `session` is recording (or opening its record). Taken before `open_task` is
/// awaited, so a task that finishes meanwhile cannot close the session's claims window under it;
/// released on refusal, on cancellation, or by `write_end` once the task is recording.
struct OpenSlot {
    session: String,
    armed: bool,
}

impl OpenSlot {
    fn take(session: &str) -> Self {
        *OPEN_TASKS.lock().entry(session.to_owned()).or_insert(0) += 1;
        Self {
            session: session.to_owned(),
            armed: true,
        }
    }

    /// The task is recording: `write_end` releases the slot.
    fn keep(mut self) {
        self.armed = false;
    }
}

impl Drop for OpenSlot {
    fn drop(&mut self) {
        if self.armed {
            leave_session(&self.session);
        }
    }
}

/// A task of `session` is over: the last one out closes the session's claims window, under one
/// lock with the count.
fn leave_session(session: &str) {
    let mut open = OPEN_TASKS.lock();
    if let Some(n) = open.get_mut(session) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            open.remove(session);
            CLAIMS.lock().remove(session);
        }
    }
}

/// Test seam: called right after a task samples its window start, by session.
#[cfg(test)]
type BeginHookMap = Mutex<HashMap<String, Arc<dyn Fn() + Send + Sync>>>;
#[cfg(test)]
use std::sync::LazyLock;
#[cfg(test)]
pub(crate) static BEGIN_HOOKS: LazyLock<BeginHookMap> = LazyLock::new(Default::default);

fn fingerprint(entry: &UsageLedgerEntry) -> String {
    wr::line_digest(&serde_json::to_vec(entry).unwrap_or_default())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Not begun yet.
    New,
    Recording,
    /// Not recorded: nonpersisting, disabled, or its begin could not be written.
    Off,
    Done,
}

struct Inner {
    phase: Phase,
    chain: Option<wr::Chain>,
    sink: Option<Arc<dyn TaskSink>>,
    calls: u32,
    totals: wr::Totals,
    gaps: BTreeSet<GapKey>,
    last_model: Option<(String, String)>,
    pending_call: bool,
    mode: PermissionMode,
    started_ms: i64,
    authority0: Option<ConservationSnapshot>,
    repair_seen: bool,
    terminal: Option<StopReason>,
    iteration_cap: bool,
    limit: Option<bool>,
}

/// `Gap` ordered by its wire name, so the `gaps` list is deterministic.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GapKey(u8);

fn gap_key(gap: wr::Gap) -> GapKey {
    GapKey(match gap {
        wr::Gap::AuxCall => 0,
        wr::Gap::InterruptedCall => 1,
        wr::Gap::UnattributedRows => 2,
        wr::Gap::WriteFailed => 3,
        wr::Gap::Capped => 4,
    })
}

fn gap_of(key: GapKey) -> wr::Gap {
    [
        wr::Gap::AuxCall,
        wr::Gap::InterruptedCall,
        wr::Gap::UnattributedRows,
        wr::Gap::WriteFailed,
        wr::Gap::Capped,
    ][key.0 as usize]
}

/// What the task starts with.
pub struct BeginInfo {
    pub provider: String,
    pub model: String,
    pub tier: wr::Tier,
    pub mode: PermissionMode,
    pub hooks_installed: bool,
}

pub struct TaskRecorder {
    scope: Arc<WorkScope>,
    port: Arc<dyn WorkRecordPort>,
    session: String,
    task: wr::H16,
    notices: mpsc::UnboundedSender<AppEvent>,
    inner: Mutex<Inner>,
    /// The final completion held until the task's `end` is durable.
    held_final: Mutex<Option<AppEvent>>,
    /// Whether a child delegated from this task's token finds the task by that token. A
    /// dispatch task never is: two overlapping dispatch tasks of one coordinator token would
    /// share the key, so a child reaches its parent only through the explicit handle its
    /// launch carries (Story 24.5).
    token_link: bool,
}

impl std::fmt::Debug for TaskRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskRecorder")
            .field("task", &self.task)
            .finish_non_exhaustive()
    }
}

impl TaskRecorder {
    /// The recorder for one admitted turn of `session`, with a fresh random task id.
    pub fn new(
        scope: Arc<WorkScope>,
        port: Arc<dyn WorkRecordPort>,
        session: String,
        notices: mpsc::UnboundedSender<AppEvent>,
    ) -> Arc<Self> {
        let mut random = [0u8; 16];
        OsRng.fill_bytes(&mut random);
        let task = wr::H16::from_bytes(&random);
        Arc::new(Self {
            scope,
            port,
            session,
            inner: Mutex::new(Inner {
                phase: Phase::New,
                chain: Some(wr::Chain::new(task.clone())),
                sink: None,
                calls: 0,
                totals: wr::Totals::default(),
                gaps: BTreeSet::new(),
                last_model: None,
                pending_call: false,
                mode: PermissionMode::Normal,
                started_ms: 0,
                authority0: None,
                repair_seen: false,
                terminal: None,
                iteration_cap: false,
                limit: None,
            }),
            task,
            notices,
            held_final: Mutex::new(None),
            token_link: true,
        })
    }

    /// A recorder that is never registered under its authority token: a dispatch task, or
    /// the turn of one delegated external agent (Story 24.5).
    pub fn new_unlinked(
        scope: Arc<WorkScope>,
        port: Arc<dyn WorkRecordPort>,
        session: String,
        notices: mpsc::UnboundedSender<AppEvent>,
    ) -> Arc<Self> {
        let linked = Self::new(scope, port, session, notices);
        match Arc::try_unwrap(linked) {
            Ok(mut recorder) => {
                recorder.token_link = false;
                Arc::new(recorder)
            }
            Err(shared) => shared,
        }
    }

    /// Publish a provider terminal: a final (not `ToolUse`) completion of a recording task is held
    /// until [`Self::release_final`]; anything else is sent now.
    pub fn publish_terminal(&self, event: AppEvent) {
        let final_completion = matches!(
            &event,
            AppEvent::ProviderChunk {
                chunk: StreamChunk::TurnComplete { stop_reason, .. },
                ..
            } if *stop_reason != StopReason::ToolUse
        );
        if final_completion && self.inner.lock().phase == Phase::Recording {
            *self.held_final.lock() = Some(event);
        } else {
            let _ = self.notices.send(event); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 24.3 — the turn producer's own channel releases the provider terminal
        }
    }

    /// Send the held final completion, once `end` is durable or its failure was reported.
    pub fn release_final(&self) {
        if let Some(event) = self.held_final.lock().take() {
            let _ = self.notices.send(event); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 24.3 — the turn producer's own channel releases the held final completion after `end`
        }
    }

    pub fn task_id(&self) -> &wr::H16 {
        &self.task
    }

    /// Whether `begin` made this task a recording one.
    pub fn is_recording(&self) -> bool {
        self.inner.lock().phase == Phase::Recording
    }

    fn notice_once(&self, why: &str) {
        notify_once(&self.session, &self.notices, why);
    }

    /// A handle that raises the one notice from a worker that outlives this future.
    fn notifier(&self) -> impl Fn(&str) + Send + 'static {
        let (session, notices) = (self.session.clone(), self.notices.clone());
        move |why| notify_once(&session, &notices, why)
    }

    fn roots_context(&self) -> (PathBuf, PathBuf) {
        (self.scope.workspace.clone(), std::env::temp_dir())
    }

    fn snapshot(&self, mode: PermissionMode) -> wr::SandboxSnapshot {
        let (workspace, temp) = self.roots_context();
        wr::SandboxSnapshot::of(
            &self.scope.sandbox,
            mode,
            &wr::RootContext {
                workspace: &workspace,
                temp: &temp,
            },
        )
    }

    /// Write `begin` and make it durable, before the task's first provider request. A task that
    /// cannot be recorded (nonpersisting, or no capacity) proceeds unrecorded; a write failure
    /// raises the one notice.
    pub async fn begin(self: &Arc<Self>, info: BeginInfo) {
        self.begin_with(info, None).await;
    }

    /// [`Self::begin`] recording `sandbox` as the task's own enforced facts (a delegated
    /// peer's confinement) instead of the session's.
    pub async fn begin_with(
        self: &Arc<Self>,
        info: BeginInfo,
        sandbox: Option<wr::SandboxSnapshot>,
    ) {
        if self.inner.lock().phase != Phase::New {
            return;
        }
        // Before the window starts: a task that finishes from here on leaves this session's
        // claims to this one. Released on every early exit and on cancellation.
        let slot = OpenSlot::take(&self.session);
        let line = {
            let mut inner = self.inner.lock();
            if inner.phase != Phase::New {
                return;
            }
            inner.started_ms = now_ms();
            #[cfg(test)]
            {
                // Released before the hook runs: the hook blocks.
                let hook = BEGIN_HOOKS.lock().get(&self.session).cloned();
                if let Some(hook) = hook {
                    hook();
                }
            }
            inner.mode = info.mode;
            let body = wr::Body::Begin(wr::BeginBody {
                agent: wr::Agent {
                    id: wr::bounded(&self.scope.agent_id, wr::AGENT_ID_MAX),
                    surface: self.scope.surface,
                    parent_task: self.scope.parent_task.clone(),
                },
                model: wr::ModelRef {
                    provider: wr::bounded(&info.provider, wr::NAME_MAX),
                    model: wr::bounded(&info.model, wr::NAME_MAX),
                    tier: info.tier,
                },
                mode: info.mode.into(),
                authority: self
                    .scope
                    .authority
                    .as_ref()
                    .map(|a| wr::AuthoritySnapshot::from_token(&a.token)),
                sandbox: sandbox.unwrap_or_else(|| self.snapshot(info.mode)),
                hooks: if info.hooks_installed {
                    wr::HooksState::Installed
                } else {
                    wr::HooksState::NotInstalled
                },
            });
            inner.last_model = Some((info.provider, info.model));
            inner.authority0 = self
                .scope
                .authority
                .as_ref()
                .and_then(|a| a.ledger.conservation(&a.token.id).ok());
            let at = inner.started_ms;
            let chain = inner.chain.as_mut().expect("a new recorder has a chain");
            let line = match chain.encode(at, &body) {
                Ok(line) => line,
                Err(e) => {
                    inner.phase = Phase::Off;
                    drop(inner);
                    self.notice_once(&e.to_string());
                    return;
                }
            };
            // What the file's owner appends if nobody is left to finish this task: nothing had
            // run yet, so the interrupted `end` is complete and carries no cost.
            let mut after_begin = chain.clone();
            let closing = after_begin
                .encode(
                    at,
                    &wr::Body::End(wr::EndBody {
                        outcome: wr::EndOutcome::Interrupted,
                        complete: true,
                        gaps: Vec::new(),
                        totals: wr::Totals::default(),
                        authority: None,
                    }),
                )
                .unwrap_or_default();
            (line, closing)
        };
        let (line, closing) = line;
        match self
            .port
            .open_task(&self.session, &self.task, &line, &closing)
            .await
        {
            Ok(sink) => {
                let mut inner = self.inner.lock();
                inner.sink = Some(sink);
                inner.phase = Phase::Recording;
                drop(inner);
                slot.keep();
                // A child delegated from this task's token reports its settlement here.
                if self.token_link
                    && let Some(authority) = &self.scope.authority
                {
                    let task: Arc<dyn WorkEvents> = self.clone();
                    crate::domain::ports::register_task_token(authority.token.id, &task);
                }
            }
            Err(WorkRecordError::NotPersisted) => self.inner.lock().phase = Phase::Off,
            Err(e) => {
                self.inner.lock().phase = Phase::Off;
                self.notice_once(&e.to_string());
            }
        }
    }

    /// Append one frame. A refused or failed write is named, never raised to the turn.
    fn push(&self, inner: &mut Inner, body: wr::Body) -> bool {
        if inner.phase != Phase::Recording {
            return false;
        }
        let terminal = body.is_terminal();
        let (Some(chain), Some(sink)) = (inner.chain.as_mut(), inner.sink.as_ref()) else {
            return false;
        };
        let mut trial = chain.clone();
        let line = match trial.encode(now_ms(), &body) {
            Ok(line) => line,
            Err(_) => {
                inner.gaps.insert(gap_key(wr::Gap::Capped));
                self.notice_once("a frame exceeds its size bound");
                return false;
            }
        };
        if !terminal && !sink.admits(line.len()) {
            inner.gaps.insert(gap_key(wr::Gap::Capped));
            self.notice_once("the record reached its size bound");
            return false;
        }
        match sink.append(&line, terminal) {
            Ok(()) => {
                *chain = trial;
                return true;
            }
            Err(WorkRecordError::Capped) => {
                inner.gaps.insert(gap_key(wr::Gap::Capped));
                self.notice_once("the record reached its size bound");
            }
            Err(e) => {
                inner.gaps.insert(gap_key(wr::Gap::WriteFailed));
                let why = e.to_string();
                self.notice_once(&why);
            }
        }
        false
    }

    /// A provider call is about to be admitted: a mode change since the last one appends a new
    /// sandbox snapshot, and the call is pending until its settlement row is recorded.
    pub fn call_admitted(&self, mode: PermissionMode) {
        let mut inner = self.inner.lock();
        if inner.phase != Phase::Recording {
            return;
        }
        inner.pending_call = true;
        if mode != inner.mode {
            inner.mode = mode;
            let body = wr::Body::Sandbox(wr::SandboxBody {
                mode: mode.into(),
                sandbox: self.snapshot(mode),
            });
            self.push(&mut inner, body);
        }
    }

    /// Claim the ledger row this call is about to append, before it is appended, so a concurrent
    /// task finishing meanwhile never counts it as nobody's.
    pub fn claim_row(&self, entry: &UsageLedgerEntry) {
        if self.inner.lock().phase != Phase::Recording {
            return;
        }
        let mut claims = CLAIMS.lock();
        let rows = claims.entry(self.session.clone()).or_default();
        if rows.len() >= CLAIMS_PER_SESSION {
            rows.drain(..CLAIMS_PER_SESSION / 2);
        }
        rows.push(fingerprint(entry));
    }

    /// The call's ledger row was appended (`appended`) or could not be: one `cost` frame carries
    /// that row's counts, and a model change since the last call appends a `model` frame first.
    pub fn call_settled(&self, entry: &UsageLedgerEntry, appended: bool) {
        let mut inner = self.inner.lock();
        if inner.phase != Phase::Recording {
            return;
        }
        inner.pending_call = false;
        if !appended {
            inner.gaps.insert(gap_key(wr::Gap::InterruptedCall));
            return;
        }
        let serving = (entry.provider_id.clone(), entry.model.clone());
        if inner.last_model.as_ref() != Some(&serving) {
            inner.last_model = Some(serving);
            let body = wr::Body::Model(wr::ModelBody {
                model: wr::ModelRef {
                    provider: wr::bounded(&entry.provider_id, wr::NAME_MAX),
                    model: wr::bounded(&entry.model, wr::NAME_MAX),
                    tier: entry.tier.into(),
                },
                call: inner.calls,
            });
            self.push(&mut inner, body);
        }
        let micros = cost_for_entry(entry, &self.scope.pricing).and_then(wr::micros_from_usd);
        let usage = &entry.usage;
        let body = wr::Body::Cost(wr::CostBody {
            call: inner.calls,
            provider: wr::bounded(&entry.provider_id, wr::NAME_MAX),
            model: wr::bounded(&entry.model, wr::NAME_MAX),
            tokens: wr::CostTokens {
                input: usage.tokens_in,
                output: usage.tokens_out,
                parent_ctx: usage.parent_ctx,
                cache_creation: usage.cache_creation_tokens,
                cache_read: usage.cache_read_tokens,
                reasoning: usage.reasoning_tokens,
            },
            provenance: match entry.provenance {
                Some(UsageProvenance::Observed) => wr::Provenance::Observed,
                Some(UsageProvenance::Unknown) => wr::Provenance::Unknown,
                None => wr::Provenance::Unmarked,
            },
            priced: micros.is_some(),
            cost_micros: micros,
            child: entry.child.as_ref().map(|c| wr::ChildRef {
                id: wr::bounded(&c.child_id, wr::NAME_MAX),
                operation: c.operation,
            }),
        });
        inner.calls = inner.calls.saturating_add(1);
        // Totals are what the durable cost frames sum to: committed only after the append.
        if self.push(&mut inner, body) {
            inner.totals.calls += 1;
            inner.totals.tokens_in += u64::from(usage.tokens_in);
            inner.totals.tokens_out += u64::from(usage.tokens_out);
            match micros {
                Some(m) => inner.totals.cost_micros = inner.totals.cost_micros.saturating_add(m),
                None => inner.totals.unpriced_calls += 1,
            }
        }
    }

    /// The turn released this terminal.
    pub fn note_terminal(&self, reason: StopReason) {
        self.inner.lock().terminal = Some(reason);
    }

    /// The turn hit its tool-iteration cap.
    pub fn note_iteration_cap(&self) {
        self.inner.lock().iteration_cap = true;
    }

    /// Write `end` (never refused for a bound), make the record durable and give back the
    /// reserve. `cancelled` is whether the turn's own cancellation had fired.
    pub async fn finish(
        &self,
        cancelled: bool,
        session_ledger: &str,
        ledger: &dyn UsageLedgerPort,
    ) {
        if self.inner.lock().phase != Phase::Recording {
            self.inner.lock().phase = Phase::Done;
            return;
        }
        let unattributed = self.unattributed_rows(session_ledger, ledger).await;
        self.settle(cancelled, unattributed).await;
    }

    /// Story 24.5: end a task that made no provider call of its own (a dispatch task, or the
    /// turn of an external agent whose usage Rustain cannot observe), so the session ledger
    /// holds nothing to reconcile for it. `unmeasured` names the gap an external turn leaves:
    /// its peer's own calls are unobserved, so its cost is not claimed complete.
    pub async fn finish_unmetered(&self, cancelled: bool, unmeasured: bool) {
        if self.inner.lock().phase != Phase::Recording {
            self.inner.lock().phase = Phase::Done;
            return;
        }
        if unmeasured {
            self.inner.lock().gaps.insert(gap_key(wr::Gap::AuxCall));
        }
        self.settle(cancelled, false).await;
    }

    async fn settle(&self, cancelled: bool, unattributed: bool) {
        let (sink, appended) = {
            let mut inner = self.inner.lock();
            if inner.phase != Phase::Recording {
                return;
            }
            if unattributed {
                inner.gaps.insert(gap_key(wr::Gap::UnattributedRows));
            }
            let outcome = Self::outcome(&inner, cancelled);
            let appended = self.write_end(&mut inner, outcome);
            (inner.sink.clone(), appended)
        };
        if let Some(sink) = sink {
            if appended {
                let notify = self.notifier();
                let worker = Arc::clone(&sink);
                // Registered before the first await: an interrupt owner can wait for it.
                let token = SettleToken::take(&self.session);
                // The worker owns the sync, the cut and the notice: dropping this future while it
                // runs changes nothing.
                let _ = tokio::task::spawn_blocking(move || {
                    let _token = token;
                    sync_or_retract(&*worker, &notify)
                })
                .await;
            } else {
                // Nothing was appended: there is nothing to sync or cut, and the frames before
                // stay as they are.
                sink.release();
            }
        }
    }

    /// The abort path: the future was dropped before it could finish. Blocking and bounded.
    fn finish_interrupted(&self) {
        let (sink, appended) = {
            let mut inner = self.inner.lock();
            if inner.phase != Phase::Recording {
                inner.phase = Phase::Done;
                return;
            }
            let appended = self.write_end(&mut inner, wr::EndOutcome::Interrupted);
            (inner.sink.clone(), appended)
        };
        if let Some(sink) = sink {
            if appended {
                sync_or_retract(&*sink, &self.notifier());
            } else {
                sink.release();
            }
        }
    }

    fn outcome(inner: &Inner, cancelled: bool) -> wr::EndOutcome {
        if inner.iteration_cap {
            wr::EndOutcome::MaxTurns
        } else if let Some(max_turns) = inner.limit {
            if max_turns {
                wr::EndOutcome::MaxTurns
            } else {
                wr::EndOutcome::Limit
            }
        } else if matches!(inner.terminal, Some(StopReason::EndTurn)) {
            wr::EndOutcome::Completed
        } else if cancelled || matches!(inner.terminal, Some(StopReason::Cancelled)) {
            wr::EndOutcome::Cancelled
        } else {
            wr::EndOutcome::Failed
        }
    }

    fn write_end(&self, inner: &mut Inner, outcome: wr::EndOutcome) -> bool {
        if inner.pending_call {
            inner.gaps.insert(gap_key(wr::Gap::InterruptedCall));
        }
        let authority = self.scope.authority.as_ref().and_then(|a| {
            let before = inner.authority0?;
            let after = a.ledger.conservation(&a.token.id).ok()?;
            let consumed = after.consumed.saturating_sub(before.consumed);
            let refunded = after.available.saturating_sub(before.available);
            Some(wr::AuthorityTotals {
                consumed: wr::BudgetAmount {
                    requests: consumed.requests,
                    cost_micros: consumed.cost_micros,
                },
                refunded: wr::BudgetAmount {
                    requests: refunded.requests,
                    cost_micros: refunded.cost_micros,
                },
                revoked: a.ledger.is_revoked(&a.token.id).unwrap_or(false),
            })
        });
        let mut gaps: Vec<wr::Gap> = inner.gaps.iter().copied().map(gap_of).collect();
        gaps.sort_by_key(|g| gap_key(*g));
        let body = wr::Body::End(wr::EndBody {
            outcome,
            complete: gaps.is_empty(),
            gaps,
            totals: inner.totals,
            authority,
        });
        let appended = self.push(inner, body);
        inner.phase = Phase::Done;
        // The open count and the session's claims go together, under one lock: the last task out
        // closes the window, whichever way it ended.
        leave_session(&self.session);
        if self.token_link
            && let Some(authority) = &self.scope.authority
        {
            crate::domain::ports::unregister_task_token(&authority.token.id);
        }
        appended
    }

    /// Whether this session's ledger holds rows from this task's window that no task of this
    /// process claimed. Never charged to this task.
    async fn unattributed_rows(&self, session_ledger: &str, ledger: &dyn UsageLedgerPort) -> bool {
        let started = self.inner.lock().started_ms;
        let Ok(rows) = ledger.read_session(session_ledger).await else {
            // The reconciliation itself failed: the record cannot claim completeness.
            return true;
        };
        let claims = CLAIMS.lock();
        let mut open = claims.get(&self.session).cloned().unwrap_or_default();
        let mut unmatched = false;
        for row in rows.iter().filter(|row| row.timestamp_ms >= started) {
            // Each claim covers exactly one row: identical rows count by multiplicity.
            match open.iter().position(|c| *c == fingerprint(row)) {
                Some(at) => {
                    open.swap_remove(at);
                }
                None => unmatched = true,
            }
        }
        unmatched
    }
}

fn mapped_hook(outcome: &HookOutcome) -> (wr::HookOutcomeName, Option<wr::HookDetail>) {
    use wr::HookDetail as D;
    use wr::HookOutcomeName as O;
    match outcome {
        HookOutcome::NotConfigured => (O::NotConfigured, None),
        HookOutcome::Passed => (O::Passed, None),
        HookOutcome::Cancelled => (O::Cancelled, None),
        HookOutcome::QualityFailed(_) => (O::QualityFailed, None),
        HookOutcome::NotApplicable(why) => (
            O::NotApplicable,
            Some(match why {
                HookIneligible::PlanMode => D::PlanMode,
                HookIneligible::Restricted => D::Restricted,
                HookIneligible::NonLocalTurn => D::NonLocalTurn,
                HookIneligible::PeerTainted => D::PeerTainted,
            }),
        ),
        HookOutcome::Refused(refusal) => (
            O::Refused,
            Some(match refusal {
                HookRefusal::ConfinementUnavailable(_) => D::ConfinementUnavailable,
                HookRefusal::WorkspaceNotBound(_) => D::WorkspaceNotBound,
                HookRefusal::WorkspaceOverlapsProtected => D::WorkspaceOverlapsProtected,
                HookRefusal::ExecutableChanged => D::ExecutableChanged,
            }),
        ),
        HookOutcome::InfrastructureFailed(failure) => (
            O::InfrastructureFailed,
            Some(match failure {
                HookFailure::UnclassifiedExit { .. } => D::UnclassifiedExit,
                HookFailure::Signalled { .. } => D::Signalled,
                HookFailure::DeadlineExceeded => D::DeadlineExceeded,
                HookFailure::StartFailed(_) => D::StartFailed,
                HookFailure::ProtocolViolation(_) => D::ProtocolViolation,
                HookFailure::CleanupUncertain => D::CleanupUncertain,
                HookFailure::Internal(_) => D::Internal,
            }),
        ),
    }
}

impl WorkEvents for TaskRecorder {
    fn hook(&self, phase: HookPhase, outcome: &HookOutcome, call_id: Option<&str>) {
        let mut inner = self.inner.lock();
        if inner.phase != Phase::Recording {
            return;
        }
        let (name, detail) = mapped_hook(outcome);
        let (evidence_len, evidence_sha256, truncated) = match outcome {
            HookOutcome::QualityFailed(evidence) => {
                let mut retained =
                    Vec::with_capacity(evidence.stdout.len() + evidence.stderr.len());
                retained.extend_from_slice(evidence.stdout.as_bytes());
                retained.extend_from_slice(evidence.stderr.as_bytes());
                let (len, digest) = wr::evidence_ref(self.task.as_str(), &retained);
                (Some(len), Some(digest), evidence.truncated)
            }
            _ => (None, None, false),
        };
        let body = wr::Body::Hook(wr::HookBody {
            phase: match phase {
                HookPhase::BeforeTool => wr::HookPhaseName::BeforeTool,
                HookPhase::AfterTool => wr::HookPhaseName::AfterTool,
                HookPhase::OnStop => wr::HookPhaseName::OnStop,
            },
            outcome: name,
            detail,
            call: call_id
                .and_then(|id| wr::H32::new(crate::domain::models::tool_output::text_digest(id))),
            evidence_len,
            evidence_sha256,
            truncated,
            repair: inner.repair_seen && phase == HookPhase::OnStop,
        });
        if phase == HookPhase::OnStop && matches!(outcome, HookOutcome::QualityFailed(_)) {
            inner.repair_seen = true;
        }
        self.push(&mut inner, body);
    }

    fn decision(
        &self,
        tool: &str,
        risk: ToolRisk,
        outcome: &ApprovalOutcome,
        resolution: PermissionResolution,
        channel: Option<&wr::ChannelRef>,
    ) {
        let outcome = match outcome {
            ApprovalOutcome::Reject { .. } => wr::DecisionOutcome::Reject,
            ApprovalOutcome::Cancel => return,
            _ => wr::DecisionOutcome::Once,
        };
        let mut inner = self.inner.lock();
        let body = wr::Body::Decision(wr::DecisionBody {
            tool: record_tool_name(tool),
            risk: risk.into(),
            outcome,
            source: match resolution {
                PermissionResolution::Operator => wr::DecisionSource::Local,
                PermissionResolution::Channel => wr::DecisionSource::Channel,
                PermissionResolution::Policy => wr::DecisionSource::Policy,
            },
            channel: channel.cloned(),
        });
        self.push(&mut inner, body);
    }

    fn child(&self, child: ChildSettlement) {
        let micros = crate::domain::services::cost_calculator::cost_for_model_usage(
            &child.model,
            &child.usage,
            &self.scope.pricing,
        )
        .and_then(wr::micros_from_usd);
        let mut inner = self.inner.lock();
        let body = wr::Body::Child(wr::ChildBody {
            child_id: wr::bounded(&child.child_id, wr::NAME_MAX),
            token: wr::H32::from_bytes(&child.token.0),
            outcome: child.outcome,
            tokens: wr::ChildTokens {
                input: child.usage.tokens_in,
                output: child.usage.tokens_out,
            },
            priced: micros.is_some(),
            cost_micros: micros,
        });
        self.push(&mut inner, body);
    }

    fn limit(&self, max_turns: bool) {
        self.inner.lock().limit = Some(max_turns);
    }
}

/// The one advisory notice per session about a record that could not be written.
fn notify_once(session: &str, notices: &mpsc::UnboundedSender<AppEvent>, why: &str) {
    if NOTIFIED.lock().insert(session.to_owned()) {
        let _ = notices.send(AppEvent::SystemNotice {
            // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 24.3 AC8 — the turn producer's own channel carries the one work-record failure notice per session
            conversation_id: Some(session.to_owned()),
            level: NoticeLevel::Advisory,
            message: format!(
                "{} ({why}); the turn continues and the record is incomplete.",
                wr::NOTICE_PREFIX
            ),
        });
    }
}

/// Make the appended `end` durable; if it cannot be, cut it off again so the record reads `open`.
/// Runs to the end on a blocking worker even if the awaiting turn is dropped. Safest choice when
/// neither the sync nor the cut works: the `end` may be visible but unsynced, and the notice says so.
fn sync_or_retract(sink: &dyn TaskSink, notify: &dyn Fn(&str)) {
    if sink.sync().is_err() {
        if sink.retract_last() {
            notify("the end of the task could not be made durable");
        } else {
            notify(
                "the end of the task could not be made durable and its removal could not be synced, so it may still be visible or reappear after a crash",
            );
        }
    }
    sink.release();
}

/// Ends the task as interrupted if the turn's future is dropped before it finished normally.
pub struct WorkGuard {
    recorder: Option<Arc<TaskRecorder>>,
}

impl WorkGuard {
    pub fn new(recorder: Option<Arc<TaskRecorder>>) -> Self {
        Self { recorder }
    }

    /// The turn finished normally: the guard no longer ends anything.
    pub fn disarm(&mut self) {
        self.recorder = None;
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        if let Some(recorder) = self.recorder.take() {
            recorder.finish_interrupted();
        }
    }
}

/// Built-in tool names are recorded as written; any other name (an MCP server's, an unknown
/// one) may carry server-chosen bytes, so only a domain-tagged digest prefix is kept.
fn record_tool_name(tool: &str) -> String {
    const BUILTIN: &[&str] = &[
        "Bash",
        "Read",
        "Write",
        "Edit",
        "MultiEdit",
        "Glob",
        "Grep",
        "WebFetch",
        "WebSearch",
        "Task",
        "AskUserQuestion",
        "NotebookEdit",
        "TodoWrite",
        "Skill",
        "ReadToolOutput",
    ];
    if BUILTIN.contains(&tool) {
        tool.to_owned()
    } else {
        // Within the 64-byte `decision.tool` bound: `ext:` and the first 60 hex of the digest.
        let digest = wr::tool_digest(tool);
        format!("ext:{}", &digest[..60.min(digest.len())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::security_adapter::SecurityAdapter;
    use crate::domain::errors::ToolError;
    use crate::domain::models::tool_call::{ApprovalSource, ToolCallRequest};
    use crate::domain::models::{ToolDefinition, ToolResult};
    use crate::domain::ports::ToolSetPort;
    use crate::domain::services::approval_runtime::ApprovalRuntime;
    use crate::domain::services::tool_scheduler::ToolScheduler;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    /// Tools that only say yes: the decisions are what is under test.
    struct Tools;

    #[async_trait::async_trait]
    impl ToolSetPort for Tools {
        fn available_tools(&self) -> Vec<ToolDefinition> {
            ["Bash", "Write", "Read"]
                .into_iter()
                .map(|name| ToolDefinition {
                    name: name.to_string(),
                    description: "test".to_string(),
                    input_schema: serde_json::json!({}),
                    parallel_safe: false,
                })
                .collect()
        }

        async fn execute(
            &self,
            _: &str,
            _: serde_json::Value,
            _: CancellationToken,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                tool_use_id: String::new(),
                content: "ok".to_string(),
                is_error: false,
                images: vec![],
            })
        }
    }

    /// Story 24.3 AC7, end to end: the real scheduler, approval runtime, channel broker and
    /// recorder over a real store. The persisted record holds one `decision` frame per resolved
    /// approval: an operator (local) answer, one that came through the channel broker, one the
    /// operator made as a session grant, and a call that grant released (policy).
    #[tokio::test]
    async fn story24_3_persisted_decision_frames_cover_local_channel_and_policy_resolutions() {
        use crate::adapters::filesystem::FileSystemStorage;
        use crate::domain::models::work_record as wr;
        use crate::domain::models::{
            ApprovalOutcome, ChannelKind, ChatMessage, Conversation, MessageRole, PermissionMode,
            PermissionResolution,
        };
        use crate::domain::ports::{StoragePort, WorkEvents, WorkRecordPort};
        use crate::domain::services::approval_runtime::ApprovalRuntimeEvent;
        use crate::domain::services::channel_approvals::{
            ChannelApprovalBroker, ChannelApprovalPolicy, ChannelIdentity, ReplyOutcome,
        };
        use crate::infrastructure::runtime::work_record::{BeginInfo, TaskRecorder, WorkScope};
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let store = FileSystemStorage::new(sessions.clone());
        store
            .save_conversation(&Conversation {
                id: "s-decide".into(),
                title: "t".into(),
                created_at: 1,
                updated_at: 1,
                messages: vec![ChatMessage {
                    id: "m0".into(),
                    role: MessageRole::User,
                    content: "row".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .await
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            Arc::new(WorkScope {
                surface: wr::Surface::Ask,
                agent_id: "rustain".into(),
                parent_task: None,
                enabled: true,
                sandbox: Arc::new(crate::domain::models::SandboxSession::off()),
                workspace: dir.path().to_path_buf(),
                pricing: Arc::new(Default::default()),
                authority: None,
            }),
            Arc::new(store.clone()) as Arc<dyn WorkRecordPort>,
            "s-decide".into(),
            tx,
        );
        recorder
            .begin(BeginInfo {
                provider: "p".into(),
                model: "m".into(),
                tier: wr::Tier::Flagship,
                mode: PermissionMode::Normal,
                hooks_installed: false,
            })
            .await;
        let approval =
            ApprovalRuntime::new(16, Arc::new(crate::adapters::noop::NoOpApprovalPersistence));
        let mut requests = approval.subscribe();
        let alice = ChannelIdentity::new(ChannelKind::Slack, "U0ALICE01");
        let broker = ChannelApprovalBroker::new(
            approval.clone(),
            ChannelApprovalPolicy::new(vec![alice.clone()]).unwrap(),
        );
        let scheduler = ToolScheduler::new(
            Arc::new(SecurityAdapter::new(dir.path().to_path_buf())),
            Arc::new(Tools),
            approval.clone(),
            16,
        );
        let events: Arc<dyn WorkEvents> = recorder.clone();
        for (step, tool) in ["Bash", "Write", "Bash", "Bash"].into_iter().enumerate() {
            let scheduler = scheduler.clone();
            let events = Arc::clone(&events);
            let file = dir.path().join("a.rs");
            let call = tokio::spawn(crate::domain::ports::WORK_EVENTS.scope(events, async move {
                scheduler
                    .schedule(
                        ApprovalSource::ForegroundTurn {
                            conversation_id: "s-decide".into(),
                        },
                        vec![ToolCallRequest {
                            id: format!("call-{step}"),
                            tool_name: tool.into(),
                            input: serde_json::json!({
                                "command": format!("echo {step}"),
                                "file_path": file,
                                "content": "x",
                            }),
                        }],
                        CancellationToken::new(),
                        None,
                    )
                    .await
            }));
            if step < 3 {
                let id = loop {
                    if let ApprovalRuntimeEvent::Requested { id, .. } =
                        tokio::time::timeout(Duration::from_secs(3), requests.recv())
                            .await
                            .unwrap()
                            .unwrap()
                    {
                        break id;
                    }
                };
                match step {
                    1 => {
                        let challenge = broker
                            .offer(&id, &alice, std::time::Instant::now())
                            .await
                            .unwrap();
                        // The loopback human reads the prompt and answers with its handle and code.
                        let at = challenge.prompt.find("`!approve ").unwrap() + "`!approve ".len();
                        let tail = &challenge.prompt[at..];
                        let reply = format!("!approve {}", &tail[..tail.find('`').unwrap()]);
                        let out = broker
                            .handle_reply(&alice, &reply, std::time::Instant::now())
                            .await;
                        assert!(matches!(out, ReplyOutcome::Decided(_)), "{out:?}");
                    }
                    2 => {
                        approval
                            .resolve(
                                &id,
                                ApprovalOutcome::AlwaysTool {
                                    tool_name: "Bash".into(),
                                },
                                PermissionResolution::Operator,
                            )
                            .await;
                    }
                    _ => {
                        approval
                            .resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
                            .await;
                    }
                }
            }
            call.await.unwrap();
        }
        recorder
            .finish(false, "s-decide", &crate::adapters::noop::NoOpUsageLedger)
            .await;
        let task = store
            .list_work_records("s-decide")
            .await
            .unwrap()
            .expect("a record exists")
            .remove(0);
        let bytes = store
            .read_work_record("s-decide", &task)
            .await
            .unwrap()
            .unwrap();
        let record = wr::read(&bytes).unwrap();
        let decisions: Vec<&wr::DecisionBody> = record
            .frames
            .iter()
            .filter_map(|f| match &f.body {
                wr::Body::Decision(d) => Some(d),
                _ => None,
            })
            .collect();
        let sources: Vec<_> = decisions
            .iter()
            .map(|d| (d.tool.as_str(), d.source))
            .collect();
        assert_eq!(
            sources,
            [
                ("Bash", wr::DecisionSource::Local),
                ("Write", wr::DecisionSource::Channel),
                ("Bash", wr::DecisionSource::Local),
                ("Bash", wr::DecisionSource::Policy),
            ]
        );
        assert_eq!(
            decisions[1].channel,
            Some(wr::sender_ref(wr::ChannelName::Slack, "U0ALICE01")),
            "the sender of the channel decision, as digest and length"
        );
        assert!(decisions[0].channel.is_none() && decisions[3].channel.is_none());
        assert!(
            !String::from_utf8_lossy(&bytes).contains("U0ALICE01"),
            "the raw sender id never reaches the file"
        );
    }
}

// ── Story 24.5: governed dispatch tasks and the turns of delegated external agents ─────────

/// The host-side route facts a dispatch task begins with. Observed on the host, never taken
/// from a peer.
#[derive(Clone, Debug)]
pub struct HostRoute {
    pub provider: String,
    pub model: String,
    pub tier: wr::Tier,
    pub mode: PermissionMode,
}

/// Opens the durable work-record task of each governed dispatch group on this host.
pub struct HostDispatchAdmitter {
    port: Arc<dyn WorkRecordPort>,
    scope: WorkScope,
    route: Arc<dyn Fn() -> HostRoute + Send + Sync>,
    notices: mpsc::UnboundedSender<AppEvent>,
}

impl HostDispatchAdmitter {
    pub fn new(
        port: Arc<dyn WorkRecordPort>,
        scope: WorkScope,
        route: Arc<dyn Fn() -> HostRoute + Send + Sync>,
        notices: mpsc::UnboundedSender<AppEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            port,
            scope,
            route,
            notices,
        })
    }
}

#[async_trait::async_trait]
impl crate::domain::ports::DispatchAdmitter for HostDispatchAdmitter {
    async fn admit(
        &self,
        admission: crate::domain::ports::DispatchAdmission,
    ) -> Option<Arc<dyn crate::domain::ports::DispatchTask>> {
        if !self.scope.enabled {
            return None;
        }
        let mut scope = self.scope.clone();
        scope.authority = Some(AuthorityBinding {
            ledger: admission.ledger,
            token: admission.token,
        });
        scope.parent_task = None;
        let scope = Arc::new(scope);
        let recorder = TaskRecorder::new_unlinked(
            Arc::clone(&scope),
            Arc::clone(&self.port),
            admission.session.clone(),
            self.notices.clone(),
        );
        let route = (self.route)();
        recorder
            .begin(BeginInfo {
                provider: route.provider,
                model: route.model,
                tier: route.tier,
                mode: route.mode,
                hooks_installed: false,
            })
            .await;
        // A task that cannot be recorded (nonpersisting session, no room) proceeds
        // unrecorded and invents no parent: its children have none to link to.
        if !recorder.is_recording() {
            return None;
        }
        Some(Arc::new(DispatchTaskImpl {
            recorder,
            scope,
            port: Arc::clone(&self.port),
            session: admission.session,
            notices: self.notices.clone(),
            route: Arc::clone(&self.route),
            label: admission.label,
        }))
    }
}

struct DispatchTaskImpl {
    recorder: Arc<TaskRecorder>,
    scope: Arc<WorkScope>,
    port: Arc<dyn WorkRecordPort>,
    session: String,
    notices: mpsc::UnboundedSender<AppEvent>,
    route: Arc<dyn Fn() -> HostRoute + Send + Sync>,
    label: String,
}

impl std::fmt::Debug for DispatchTaskImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchTask")
            .field("task", self.recorder.task_id())
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl crate::domain::ports::DispatchTask for DispatchTaskImpl {
    fn task_id(&self) -> wr::H16 {
        self.recorder.task_id().clone()
    }

    fn events(&self) -> Arc<dyn WorkEvents> {
        self.recorder.clone()
    }

    fn child_turn(
        &self,
        facts: crate::domain::ports::ChildTurnFacts,
    ) -> Arc<dyn crate::domain::ports::ChildTurnRecord> {
        let mut scope = (*self.scope).clone();
        scope.surface = wr::Surface::Subagent;
        scope.agent_id = wr::bounded(&facts.agent_id, wr::AGENT_ID_MAX);
        scope.parent_task = Some(self.recorder.task_id().clone());
        scope.authority = self
            .scope
            .authority
            .as_ref()
            .map(|parent| AuthorityBinding {
                ledger: Arc::clone(&parent.ledger),
                token: facts.token.clone(),
            });
        let recorder = TaskRecorder::new_unlinked(
            Arc::new(scope),
            Arc::clone(&self.port),
            self.session.clone(),
            self.notices.clone(),
        );
        Arc::new(ExternalTurn {
            recorder,
            profile: facts.profile,
            tier: facts.tier.into(),
            mode: (self.route)().mode,
        })
    }

    async fn close(&self, cancelled: bool) {
        // A cancelled or abandoned group is recorded as such, never as a completed one.
        self.recorder.note_terminal(if cancelled {
            StopReason::Cancelled
        } else {
            StopReason::EndTurn
        });
        self.recorder.finish_unmetered(cancelled, false).await;
    }
}

/// The record of one external agent's turn: begins before the peer starts, ends when it ends.
struct ExternalTurn {
    recorder: Arc<TaskRecorder>,
    profile: String,
    tier: wr::Tier,
    mode: PermissionMode,
}

#[async_trait::async_trait]
impl crate::domain::ports::ChildTurnRecord for ExternalTurn {
    async fn begin(&self, sandbox: wr::SandboxSnapshot) {
        // Host-observed route metadata: the operator's profile name, labelled as an external
        // route. The peer's own model and provider are not known to the host and are not
        // invented here. The sandbox facts are the prepared, enforced grants of the peer.
        self.recorder
            .begin_with(
                BeginInfo {
                    provider: "acp".to_owned(),
                    model: format!("profile:{}", self.profile),
                    tier: self.tier,
                    mode: self.mode,
                    hooks_installed: false,
                },
                Some(sandbox),
            )
            .await;
    }

    fn events(&self) -> Arc<dyn WorkEvents> {
        self.recorder.clone()
    }

    async fn finish(&self, end: crate::domain::ports::ChildTurnEnd) {
        use crate::domain::ports::ChildTurnEnd;
        if end == ChildTurnEnd::Completed {
            self.recorder.note_terminal(StopReason::EndTurn);
        }
        // The peer's own provider calls are never observed: its cost is not claimed complete.
        self.recorder
            .finish_unmetered(end == ChildTurnEnd::Cancelled, true)
            .await;
    }
}
