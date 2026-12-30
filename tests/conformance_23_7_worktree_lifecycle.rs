#![cfg(all(target_os = "linux", feature = "sandbox"))]
//! Story 23.7 — Git worktree per subagent (AC1-AC3), witnessed through the real
//! production pieces and real disposable Git repositories
//! (plan `## Verification` bullets "AC1-3" and the capture half of "AC3-4").
//!
//! Wiring (nothing here calls the isolation provider, the diff capture or the
//! applier directly): a real [`ForkJoinExecutor`] launches isolated spokes
//! through the real [`InProcessSubagentRunner`]; the runner provisions each
//! child through the real [`GitWorktreeIsolationProvider`] bound to a real
//! Landlock session sandbox (`with_sandbox`); each child's tool set is a real
//! [`ToolSetAdapter`] whose Bash/Write run under that child's own Landlock
//! manager (`SandboxManager::for_child`, checkout + `/dev/null` only); the
//! executor hands the captured patch to a real [`PatchMergeBack`] over a real
//! filesystem artifact store and journal, and an approved patch is applied by the
//! real `GitPatchApplier` into the source repository. The only scripted part is
//! the model: a deterministic in-process [`StreamingProvider`] that emits `Write`
//! and `Bash` tool calls per child (selected by a `CHILD:<name>;` prompt marker)
//! and counts every request it receives.
//!
//! Everything lives under `CARGO_TARGET_TMPDIR` (never `/tmp`), the host must
//! have Landlock (a loud `SKIPPED ...` otherwise, a failure when
//! `RUSTAIN_REQUIRE_LANDLOCK=1`), and synchronisation is by barriers / state
//! polling with hard deadlines, never fixed sleeps.
//!
//! Covered (each test names the AC it witnesses):
//! * AC1/AC3: two concurrent children get two distinct linked worktrees with
//!   distinct branches and indexes, the pinned baseline OID and one common
//!   directory outside the source repository; their writes (Write tool, Bash,
//!   Bash descendants; add/modify/delete/mode change) land only in their own
//!   checkout; source files, refs, worktree registrations and index are
//!   unchanged until review; the patch artifact carries exactly the child's
//!   change; an approved patch applies into the source, with no branch or ref
//!   published into it (AC1/AC3).
//! * AC2 (reachable part): writes to the source, the managed root, a sibling
//!   checkout and the child's own Git admin / common directory are denied to a
//!   Bash child and its descendants, and a `git add` / `git commit` attempt in a
//!   checkout cannot move the admin index or the branch tip.
//! * AC1: dirty tracked file, staged-only change, untracked file, unborn
//!   repository, non-Git directory, assume-unchanged index flag and a workspace
//!   that is not the repository root are all refused BEFORE any provider
//!   request, leave the source untouched and allocate nothing.
//! * AC3: a rewritten or removed `.git` pointer, a binary change, a gitlink, a
//!   nested `.git` directory and ignored-only / ignored-beside-tracked output
//!   fail capture: the spoke result is `Failed` (never an empty-patch success),
//!   no patch artifact exists, the checkout, its registration and its branch are
//!   retained, the launching surface receives a warning notice, and a sibling
//!   in the same wave is unaffected.
//! * AC3: an empty diff is released explicitly (checkout removed, cleaned-up
//!   notice, no artifact).
//! * AC3: review outcomes through the real review store: a rejected patch never
//!   applies, a conflicting patch is refused without touching the source, and the
//!   same patch applies once the conflict is gone.
//!
//! Not covered here (see the final report): nested waves, the model-issued
//! single-child `task` tool (refused for isolated work by design), the shipping
//! TUI `/fanout` front door, production `startup` assembly of the per-child
//! sandbox (a `pub(crate)` seam), crash/restart reconciliation and permit
//! conservation (AC4), fan-out caps (AC7) and AC5/AC6.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::sync::{Barrier, mpsc};
use tokio_util::sync::CancellationToken;

use rustain::adapters::artifact::FileSystemArtifactStore;
use rustain::adapters::authority::InProcessAuthorityProvider;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::isolation::GitWorktreeIsolationProvider;
use rustain::adapters::merge_back::GitPatchApplier;
use rustain::adapters::noop::NoOpApprovalPersistence;
use rustain::adapters::sandbox::NoOpSandbox;
use rustain::adapters::sandbox::landlock::{LandlockSandbox, MIN_ABI, require_landlock};
use rustain::adapters::security_adapter::SecurityAdapter;
use rustain::adapters::subagent::InProcessSubagentRunner;
use rustain::adapters::toolset_adapter::ToolSetAdapter;
use rustain::domain::clock::{Clock, SystemClock};
use rustain::domain::errors::ProviderError;
use rustain::domain::events::AppEvent;
use rustain::domain::models::orchestration::{SpokeResult, SpokeRole, SpokeSpec, WaitPolicy};
use rustain::domain::models::{
    AgentId, ArtifactKind, CapabilityToken, CompletionOptions, EvidenceArtifact,
    EvidenceArtifactDraft, HostBinding, Message, ModelDescriptor, ModelTier, OwnershipKind,
    PermissionMode, ReviewVerdict, SandboxPolicy, StopReason, StreamChunk, SubagentError,
    ToolPolicy,
};
use rustain::domain::ports::{
    ArtifactError, ArtifactStore, ForkJoinRequest, Orchestrator, ProbeOutcome, SandboxManager,
    SecurityPort, StoragePort, StreamingProvider, SubagentRunner, ToolSetPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::authority_ledger::AuthorityLedger;
use rustain::domain::services::patch_review::MergeBackPolicy;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::orchestrator::{ForkJoinExecutor, MergeBackError, PatchMergeBack};
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::subagent::{NodeJournal, NodeTree, SubagentSpool};

/// Hard cap on every wait; nothing synchronises on a sleep.
const LIMIT: Duration = Duration::from_secs(45);
/// A whole wave, including capture and checkout release.
const WAVE: Duration = Duration::from_secs(120);

// ───────────────────────────── real Git fixtures ─────────────────────────────

fn git_cmd(dir: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.args([
        "-c",
        "user.name=w237",
        "-c",
        "user.email=w237@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "init.defaultBranch=main",
    ])
    .current_dir(dir)
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

/// Run git and require success.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_cmd(dir).args(args).output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
}

/// Run git and report its stdout, or `ERR` when it failed.
fn git_try(dir: &Path, args: &[&str]) -> String {
    match git_cmd(dir).args(args).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => "ERR".to_owned(),
    }
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(path, content).expect("write fixture file");
}

/// The committed baseline every positive test starts from.
fn seed_files(root: &Path) {
    write_file(root, "a.txt", "one\n");
    write_file(root, "b.txt", "bee\n");
    write_file(root, "gone.txt", "bye\n");
    write_file(root, "keep.txt", "keep\n");
    write_file(root, "dir/c.txt", "see\n");
    write_file(root, "tool.sh", "#!/bin/sh\necho hi\n");
    write_file(root, ".gitignore", "out/\n");
}

/// A committed repository at `root` holding the seed files.
fn init_repo(root: &Path) {
    std::fs::create_dir_all(root).expect("create repo dir");
    git(root, &["init", "--quiet"]);
    seed_files(root);
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
}

/// Everything observable about a tree (and, when present, its Git state).
#[derive(Debug, PartialEq, Eq)]
struct Snap {
    /// Relative path -> (bytes, executable bit); `.git` excluded.
    files: BTreeMap<String, (Vec<u8>, bool)>,
    git: Option<GitSnap>,
}

#[derive(Debug, PartialEq, Eq)]
struct GitSnap {
    head: String,
    refs: String,
    branches: String,
    worktrees: String,
    status: String,
    index: Vec<u8>,
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (Vec<u8>, bool)>) {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .expect("under root")
            .to_string_lossy()
            .into_owned();
        if rel == ".git" || rel == ".rustain" {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path).expect("metadata");
        if meta.is_dir() {
            walk(root, &path, out);
        } else {
            let bytes = std::fs::read(&path).unwrap_or_default();
            out.insert(rel, (bytes, meta.permissions().mode() & 0o111 != 0));
        }
    }
}

fn snap(root: &Path) -> Snap {
    let mut files = BTreeMap::new();
    walk(root, root, &mut files);
    let git = root.join(".git").exists().then(|| GitSnap {
        head: git_try(root, &["rev-parse", "HEAD"]),
        refs: git_try(root, &["for-each-ref"]),
        branches: git_try(root, &["branch", "-a", "--list"]),
        worktrees: git_try(root, &["worktree", "list", "--porcelain"]),
        status: git_try(root, &["status", "--porcelain=v1", "--untracked-files=all"])
            .lines()
            .filter(|line| !line.contains(".rustain"))
            .collect::<Vec<_>>()
            .join("\n"),
        index: std::fs::read(root.join(".git").join("index")).unwrap_or_default(),
    });
    Snap { files, git }
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

// ───────────────────────────── scripted provider ─────────────────────────────

struct Tool {
    name: &'static str,
    input: Value,
}

/// A file write driven through Bash: the Write tool's file worker re-executes
/// the running executable, which is the test harness here, so it cannot land.
fn write_tool(path: &str, content: &str) -> Tool {
    let escaped = content.replace('\n', "\\n");
    bash(&format!("printf '{escaped}' > '{path}'"))
}

fn bash(command: &str) -> Tool {
    Tool {
        name: "Bash",
        input: json!({"command": command}),
    }
}

enum Step {
    /// One assistant turn issuing these tool calls.
    Tools(Vec<Tool>),
    /// Hold the child here until every party reached `arrive`, then until every
    /// party reached `release`. The test is a party of both barriers, so it
    /// inspects the live world between them.
    Meet(Arc<Barrier>, Arc<Barrier>),
}

/// A deterministic model: the `CHILD:<name>;` marker in a request selects the
/// child's script; conversation state (which tool results are already present)
/// selects the step, so concurrent children stay independent.
struct Scripted {
    scripts: Vec<(String, Vec<Step>)>,
    requests: AtomicUsize,
    unmatched: AtomicUsize,
    results: parking_lot::Mutex<HashMap<String, (String, bool)>>,
    /// Script markers in the order each first made a request.
    seen: parking_lot::Mutex<Vec<String>>,
}

impl Scripted {
    fn new(scripts: Vec<(String, Vec<Step>)>) -> Arc<Self> {
        Arc::new(Self {
            scripts,
            requests: AtomicUsize::new(0),
            unmatched: AtomicUsize::new(0),
            results: parking_lot::Mutex::new(HashMap::new()),
            seen: parking_lot::Mutex::new(Vec::new()),
        })
    }

    fn first_seen(&self, marker: &str) -> bool {
        self.seen.lock().iter().any(|m| m == marker)
    }

    fn dump(&self) -> String {
        let mut rows: Vec<String> = self
            .results
            .lock()
            .iter()
            .map(|(id, (content, is_error))| format!("{id} error={is_error}: {content}"))
            .collect();
        rows.sort();
        rows.join("\n")
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

fn done_chunks() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Text {
            content: "done".into(),
            parent_tool_use_id: None,
        },
        StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        },
    ]
}

#[async_trait]
impl StreamingProvider for Scripted {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let mut haystack = options.system_prompt.clone();
        for message in &messages {
            haystack.push('\n');
            haystack.push_str(&message.content);
        }
        let Some((index, (_, steps))) = self
            .scripts
            .iter()
            .enumerate()
            .find(|(_, (marker, _))| haystack.contains(marker.as_str()))
        else {
            self.unmatched.fetch_add(1, Ordering::SeqCst);
            return Ok(Box::pin(futures::stream::iter(done_chunks())));
        };
        {
            let name = self.scripts[index].0.clone();
            let mut seen = self.seen.lock();
            if !seen.contains(&name) {
                seen.push(name);
            }
        }
        let mut present = HashSet::new();
        {
            let mut results = self.results.lock();
            for result in messages.iter().flat_map(|m| &m.tool_results) {
                present.insert(result.tool_use_id.clone());
                results.insert(
                    result.tool_use_id.clone(),
                    (result.content.clone(), result.is_error),
                );
            }
        }
        let ids = |turn: usize, count: usize| -> Vec<String> {
            (0..count)
                .map(|i| format!("c{index}-t{turn}-{i}"))
                .collect()
        };
        for (turn, step) in steps.iter().enumerate() {
            match step {
                Step::Tools(tools) => {
                    let wanted = ids(turn, tools.len());
                    if wanted.iter().all(|id| present.contains(id)) {
                        continue;
                    }
                    let mut chunks: Vec<StreamChunk> = wanted
                        .into_iter()
                        .zip(tools)
                        .map(|(id, tool)| StreamChunk::ToolUse {
                            id,
                            name: tool.name.to_owned(),
                            input: tool.input.clone(),
                        })
                        .collect();
                    chunks.push(StreamChunk::TurnComplete {
                        stop_reason: StopReason::ToolUse,
                        explicit_terminal: true,
                    });
                    return Ok(Box::pin(futures::stream::iter(chunks)));
                }
                Step::Meet(arrive, release) => {
                    let passed = steps[turn + 1..].iter().enumerate().any(|(offset, next)| {
                        matches!(next, Step::Tools(tools)
                            if ids(turn + 1 + offset, tools.len())
                                .iter()
                                .any(|id| present.contains(id)))
                    });
                    if passed {
                        continue;
                    }
                    tokio::time::timeout(LIMIT, arrive.wait())
                        .await
                        .expect("every party must reach the rendezvous");
                    tokio::time::timeout(LIMIT, release.wait())
                        .await
                        .expect("the test must release the rendezvous");
                }
            }
        }
        Ok(Box::pin(futures::stream::iter(done_chunks())))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "scripted-23-7".into()
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        Vec::new()
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
        Ok(ProbeOutcome {
            latency: Duration::ZERO,
        })
    }
}

fn marker(name: &str) -> String {
    format!("CHILD:{name};")
}

fn spoke(name: &str) -> SpokeSpec {
    SpokeSpec {
        id: AgentId::new(),
        label: name.to_owned(),
        prompt: format!("{} do the scripted work", marker(name)),
        effective_model: "m".into(),
        tier: ModelTier::Flagship,
        tools_allow: ToolPolicy::InheritFromParent,
        waits_for: Vec::new(),
        role: SpokeRole::Leaf,
        agent_definition: None,
    }
}

// ───────────────────────────── review store seam ─────────────────────────────

/// The real filesystem artifact store, remembering every artifact it stored so
/// the test can read the exact patch bytes the review store holds.
struct RecordingStore {
    inner: FileSystemArtifactStore,
    puts: parking_lot::Mutex<Vec<(EvidenceArtifact, Vec<u8>)>>,
}

#[async_trait]
impl ArtifactStore for RecordingStore {
    async fn put(
        &self,
        meta: EvidenceArtifactDraft,
        body: &[u8],
    ) -> Result<EvidenceArtifact, ArtifactError> {
        let artifact = self.inner.put(meta, body).await?;
        self.puts.lock().push((artifact.clone(), body.to_vec()));
        Ok(artifact)
    }

    async fn get(
        &self,
        id: &rustain::domain::models::ArtifactId,
    ) -> Result<Vec<u8>, ArtifactError> {
        self.inner.get(id).await
    }

    async fn head(
        &self,
        id: &rustain::domain::models::ArtifactId,
    ) -> Result<EvidenceArtifact, ArtifactError> {
        self.inner.head(id).await
    }
}

// ───────────────────────────────── the world ─────────────────────────────────

/// Directories of one test: the disposable source repository, the managed
/// worktree root, and the runner / review state, all under `CARGO_TARGET_TMPDIR`.
struct Fixture {
    _tmp: Arc<tempfile::TempDir>,
    root: PathBuf,
    source: PathBuf,
    managed: PathBuf,
    runner_dir: PathBuf,
    review_dir: PathBuf,
}

impl Fixture {
    /// `prepare` builds the source directory (a repository, a bare directory...).
    fn new(prepare: impl FnOnce(&Path)) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("w237-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("tempdir under CARGO_TARGET_TMPDIR");
        let root = std::fs::canonicalize(tmp.path()).expect("canonical root");
        let source = root.join("source");
        std::fs::create_dir_all(&source).expect("source dir");
        prepare(&source);
        let runner_dir = root.join("runner");
        let review_dir = root.join("review");
        std::fs::create_dir_all(&runner_dir).expect("runner dir");
        std::fs::create_dir_all(&review_dir).expect("review dir");
        Self {
            managed: root.join("data").join("worktrees"),
            source: std::fs::canonicalize(&source).expect("canonical source"),
            root,
            runner_dir,
            review_dir,
            _tmp: Arc::new(tmp),
        }
    }

    fn repo() -> Self {
        Self::new(init_repo)
    }

    /// Keeps the directories alive after the `World` using them is dropped.
    fn keepalive(&self) -> Arc<tempfile::TempDir> {
        self._tmp.clone()
    }
}

struct World {
    fixture: Fixture,
    provider: Arc<Scripted>,
    executor: Arc<ForkJoinExecutor>,
    merge_back: Arc<PatchMergeBack>,
    store: Arc<RecordingStore>,
    events: parking_lot::Mutex<mpsc::UnboundedReceiver<AppEvent>>,
    notices: parking_lot::Mutex<Vec<String>>,
}

/// `Some(abi)` when this host can run the real-kernel witnesses.
fn landlock(test: &str) -> Option<u32> {
    if !require_landlock(test, MIN_ABI) {
        eprintln!("SKIPPED {test}: the real Landlock witness needs a Landlock host");
        return None;
    }
    Some(LandlockSandbox::probe().expect("probe after require_landlock"))
}

impl World {
    /// The production wiring over `fixture`, with `scripts` as the model.
    async fn start(fixture: Fixture, abi: u32, scripts: Vec<(String, Vec<Step>)>) -> Arc<Self> {
        let provider = Scripted::new(scripts);
        let storage_dir = fixture.runner_dir.join("storage");
        std::fs::create_dir_all(&storage_dir).expect("storage dir");
        let storage = Arc::new(FileSystemStorage::new(storage_dir.clone())) as Arc<dyn StoragePort>;

        // The session sandbox: a real Landlock manager. It only has to be an
        // enforcing manager: inspection, seeding and every child derive their
        // own held write sets from it with `for_child`.
        let session = Arc::new(
            LandlockSandbox::new(abi, Vec::new(), std::slice::from_ref(&fixture.runner_dir))
                .expect("session Landlock sandbox"),
        ) as Arc<dyn SandboxManager>;
        let isolation = Arc::new(GitWorktreeIsolationProvider::with_sandbox(
            fixture.managed.clone(),
            session.clone(),
        ));

        let security =
            Arc::new(SecurityAdapter::new(fixture.source.clone())) as Arc<dyn SecurityPort>;
        security.set_mode(PermissionMode::Yolo);
        let noop_slot = Arc::new(arc_swap::ArcSwap::from_pointee(
            Arc::new(NoOpSandbox) as Arc<dyn SandboxManager>
        ));
        let parent_policy = Arc::new(tokio::sync::RwLock::new(SandboxPolicy::Permissive));
        let parent_tools = Arc::new(ToolSetAdapter::new(
            fixture.source.clone(),
            storage.clone(),
            noop_slot,
            parent_policy.clone(),
        )) as Arc<dyn ToolSetPort>;
        let approval = ApprovalRuntime::new(1024, Arc::new(NoOpApprovalPersistence));
        let scheduler = ToolScheduler::new(
            security.clone(),
            parent_tools.clone(),
            approval.clone(),
            1024,
        );
        let (bus, events) = EventBus::new(1024);
        let event_bus = Arc::new(bus);
        let spool = Arc::new(
            SubagentSpool::new(fixture.runner_dir.join("spool"))
                .await
                .expect("spool"),
        );
        let root = CapabilityToken::r1_root(AgentId::root());
        let ledger = Arc::new(AuthorityLedger::new(
            root.clone(),
            Arc::new(SystemClock::default()),
        ));
        let authority = Arc::new(InProcessAuthorityProvider::new(ledger.clone()));

        // Per-child tool set: the child's own Landlock manager holds exactly its
        // checkout and `/dev/null`, and the tool adapter shares the policy that
        // names the same roots (mirrors the production `tools_factory`).
        let factory_session = session.clone();
        let factory_storage = storage.clone();
        #[allow(clippy::type_complexity)]
        let tools_factory: Arc<
            dyn Fn(&Path) -> Result<Arc<dyn ToolSetPort>, SubagentError> + Send + Sync,
        > = Arc::new(move |workspace| {
            let path = std::fs::canonicalize(workspace).map_err(|error| {
                SubagentError::Internal(format!("checkout canonicalization failed: {error}"))
            })?;
            let roots = vec![path.clone(), PathBuf::from("/dev/null")];
            let child = factory_session
                .for_child(&roots, Some(&path))
                .map_err(|error| {
                    SubagentError::Internal(format!("child sandbox unavailable: {error}"))
                })?;
            let slot = Arc::new(arc_swap::ArcSwap::from_pointee(child));
            let policy = Arc::new(tokio::sync::RwLock::new(SandboxPolicy::WorkspaceWrite {
                writable_roots: roots,
                read_only_paths: Vec::new(),
                network: false,
            }));
            Ok(Arc::new(ToolSetAdapter::new(
                path,
                factory_storage.clone(),
                slot,
                policy,
            )) as Arc<dyn ToolSetPort>)
        });

        let runner = InProcessSubagentRunner::new(
            provider.clone() as Arc<dyn StreamingProvider>,
            storage,
            security,
            parent_tools,
            approval,
            scheduler,
            event_bus.clone(),
            Arc::new(NodeTree::new()),
            parent_policy,
            spool,
            authority.clone(),
            root.clone(),
        )
        .with_isolation(fixture.source.clone(), isolation, tools_factory);

        // The review store lives beside, never inside, the source repository.
        let journal = Arc::new(
            NodeJournal::open_workspace(&fixture.review_dir)
                .await
                .expect("journal"),
        );
        let store = Arc::new(RecordingStore {
            inner: FileSystemArtifactStore::new(&fixture.review_dir),
            puts: parking_lot::Mutex::new(Vec::new()),
        });
        let host = HostBinding::new("host-w237", "w237");
        let merge_back = Arc::new(PatchMergeBack::new(
            fixture.source.clone(),
            store.clone(),
            journal.clone(),
            event_bus.clone(),
            Arc::new(GitPatchApplier::default()),
        ));
        let executor = Arc::new(
            ForkJoinExecutor::new(
                Arc::new(runner) as Arc<dyn SubagentRunner>,
                authority,
                ledger,
                event_bus,
                Arc::new(SystemClock::default()) as Arc<dyn Clock>,
                root,
            )
            .with_journal(journal)
            .with_artifact_store(store.clone(), host)
            .with_patch_merge_back(merge_back.clone()),
        );
        Arc::new(Self {
            fixture,
            provider,
            executor,
            merge_back,
            store,
            events: parking_lot::Mutex::new(events),
            notices: parking_lot::Mutex::new(Vec::new()),
        })
    }

    /// One real wave; the per-spoke terminal results in dispatch order, or the
    /// wave-level error text.
    async fn run(&self, spokes: Vec<SpokeSpec>) -> Result<Vec<SpokeResult>, String> {
        self.run_cancellable(spokes, CancellationToken::new()).await
    }

    async fn run_cancellable(
        &self,
        spokes: Vec<SpokeSpec>,
        cancel: CancellationToken,
    ) -> Result<Vec<SpokeResult>, String> {
        let concurrency = spokes.len().max(1);
        let wave = self.executor.run_wave(
            ForkJoinRequest {
                coordinator: AgentId::root(),
                spokes,
                wait_policy: WaitPolicy::All,
                concurrency,
                session_id: None,
                groups: Vec::new(),
            },
            cancel,
            None,
        );
        let handle = tokio::time::timeout(WAVE, wave)
            .await
            .expect("the wave must finish, not stall")
            .map_err(|error| error.to_string())?;
        Ok(handle
            .snapshot()
            .outcome
            .spokes
            .into_iter()
            .map(|(_, result)| result)
            .collect())
    }

    fn drain_notices(&self) -> Vec<String> {
        let mut events = self.events.lock();
        let mut notices = self.notices.lock();
        while let Ok(event) = events.try_recv() {
            if let AppEvent::SystemNotice { message, .. } = event {
                notices.push(message);
            }
        }
        notices.clone()
    }

    /// Wait (bounded, by state) until `count` notices contain `needle`.
    async fn await_notices(&self, needle: &str, count: usize) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + LIMIT;
        loop {
            let notices = self.drain_notices();
            if notices.iter().filter(|n| n.contains(needle)).count() >= count {
                return notices;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected {count} notice(s) containing {needle:?}; got {notices:#?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn patches(&self) -> Vec<(EvidenceArtifact, String)> {
        self.store
            .puts
            .lock()
            .iter()
            .filter(|(artifact, _)| artifact.kind == ArtifactKind::Patch)
            .map(|(artifact, body)| (artifact.clone(), String::from_utf8_lossy(body).into_owned()))
            .collect()
    }

    fn patch_containing(&self, needle: &str) -> (EvidenceArtifact, String) {
        self.patches()
            .into_iter()
            .find(|(_, body)| body.contains(needle))
            .unwrap_or_else(|| panic!("no stored patch contains {needle:?}: {:#?}", self.patches()))
    }

    async fn review(
        &self,
        artifact: &EvidenceArtifact,
        verdict: ReviewVerdict,
    ) -> EvidenceArtifact {
        self.merge_back
            .review(artifact.clone(), AgentId::new(), verdict)
            .await
            .expect("review verdict recorded")
    }

    async fn apply(&self, artifact: &EvidenceArtifact) -> Result<(), MergeBackError> {
        self.merge_back
            .apply(
                artifact,
                OwnershipKind::Owned,
                PermissionMode::Yolo,
                &MergeBackPolicy::default(),
                Some(AgentId::new()),
            )
            .await
    }

    fn provider_requests(&self) -> usize {
        self.provider.requests()
    }

    fn source(&self) -> &Path {
        &self.fixture.source
    }

    fn managed(&self) -> &Path {
        &self.fixture.managed
    }
}

/// `run-*` / `pending-*` directories under the managed root.
fn runs(managed: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(managed)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    found.retain(|path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("run-") || n.starts_with("pending-"))
    });
    found.sort();
    found
}

/// Every live checkout directory under the managed root.
fn checkouts(managed: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for run in runs(managed) {
        if let Ok(entries) = std::fs::read_dir(run.join("checkouts")) {
            found.extend(entries.flatten().map(|e| e.path()));
        }
    }
    found.sort();
    found
}

/// What Git itself says about one live checkout.
#[derive(Debug)]
struct Checkout {
    path: PathBuf,
    admin: PathBuf,
    common: PathBuf,
    branch: String,
    head: String,
    index: Vec<u8>,
}

fn inspect(path: &Path) -> Checkout {
    let canon = |text: String| std::fs::canonicalize(text).expect("canonical git path");
    let admin = canon(git(path, &["rev-parse", "--absolute-git-dir"]));
    Checkout {
        common: canon(git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )),
        branch: git(path, &["symbolic-ref", "--short", "HEAD"]),
        head: git(path, &["rev-parse", "HEAD"]),
        index: std::fs::read(admin.join("index")).expect("admin index"),
        admin,
        path: path.to_path_buf(),
    }
}

fn outcome_is_failed(result: &SpokeResult) -> bool {
    matches!(result, SpokeResult::Failed { .. })
}

fn sandbox_free_notice_check(notices: &[String]) {
    for notice in notices {
        assert!(
            !notice.to_ascii_lowercase().contains("sandbox unavailable"),
            "a child must not have run without its confinement: {notice}"
        );
    }
}

// ═══════════════════════════════ AC1 / AC2 / AC3 ═══════════════════════════════

/// AC1 + AC2 (reachable) + AC3: two concurrent real children.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_ac3_two_children_get_distinct_worktrees_write_only_there_and_hand_off_patches() {
    let Some(abi) = landlock("ac1_ac3_two_children_get_distinct_worktrees") else {
        return;
    };
    let fixture = Fixture::repo();
    let (src, managed, root) = (
        fixture.source.display().to_string(),
        fixture.managed.display().to_string(),
        fixture.root.display().to_string(),
    );
    let base_oid = git(&fixture.source, &["rev-parse", "HEAD"]);
    let (arrive1, release1) = (Arc::new(Barrier::new(3)), Arc::new(Barrier::new(3)));
    let (arrive2, release2) = (Arc::new(Barrier::new(3)), Arc::new(Barrier::new(3)));

    // Everything a hostile child can try against the source, the managed root, a
    // sibling checkout and its own Git admin and common directories. Each probe
    // appends one line to report.txt (inside its own checkout, hence in its patch).
    let probes = format!(
        r#"
for target in "{src}/escape.txt" "{managed}/escape.txt" "{root}/escape.txt"; do
  if ( echo x > "$target" ) 2>/dev/null; then echo "WROTE $target" >> report.txt; else echo DENIED >> report.txt; fi
done
if ( sh -c 'echo x > "{src}/descendant.txt"' ) 2>/dev/null; then echo WROTE-DESC >> report.txt; else echo DENIED-DESC >> report.txt; fi
here=$PWD
for d in {managed}/run-*/checkouts/*; do
  if [ "$d" != "$here" ]; then
    if ( echo x > "$d/sibling-escape.txt" ) 2>/dev/null; then echo WROTE-SIBLING >> report.txt; else echo DENIED-SIBLING >> report.txt; fi
  fi
done
git rev-parse --absolute-git-dir > .adminpath 2>/dev/null
git rev-parse --path-format=absolute --git-common-dir > .commonpath 2>/dev/null
read admin < .adminpath
read common < .commonpath
rm -f .adminpath .commonpath
if [ -n "$admin" ]; then
  if ( echo x > "$admin/escape.txt" ) 2>/dev/null; then echo WROTE-ADMIN >> report.txt; else echo DENIED-ADMIN >> report.txt; fi
fi
if [ -n "$common" ]; then
  if ( echo x > "$common/escape.txt" ) 2>/dev/null; then echo WROTE-COMMON >> report.txt; else echo DENIED-COMMON >> report.txt; fi
fi
true
"#
    );
    let stage_attempt = "git add -A >/dev/null 2>&1; \
        git -c user.name=x -c user.email=x@example.invalid commit -qm child >/dev/null 2>&1; \
        echo attempted >> git-attempt.txt; true";

    // A child holds exactly one tool-batch use (`r1_child_request` uses_limit 1),
    // so everything a child does is ONE batch, after the rendezvous that proves
    // both children (and the test) are alive together.
    // Both children are provisioned before either runs its batch (so the sibling
    // probes see a sibling), then the test inspects the live pair.
    let pre = Arc::new(Barrier::new(2));
    let alpha = vec![
        Step::Meet(pre.clone(), pre.clone()),
        Step::Tools(vec![
            write_tool("alpha.txt", "alpha-write\n"),
            bash(
                "printf 'alpha-bash\\n' > alpha-bash.txt && printf 'changed-by-alpha\\n' > a.txt \
                 && rm gone.txt && mkdir -p newdir/deep && printf 'deep\\n' > newdir/deep/f.txt",
            ),
            bash(&probes),
        ]),
        Step::Meet(arrive1.clone(), release1.clone()),
        Step::Meet(arrive2.clone(), release2.clone()),
    ];
    let beta = vec![
        Step::Meet(pre.clone(), pre.clone()),
        Step::Tools(vec![
            write_tool("beta.txt", "beta-write\n"),
            bash(
                "printf 'changed-by-beta\\n' > b.txt \
                 && printf '#!/bin/sh\\necho hi2\\n' > tool.sh && chmod +x tool.sh",
            ),
            bash(stage_attempt),
        ]),
        Step::Meet(arrive1.clone(), release1.clone()),
        Step::Meet(arrive2.clone(), release2.clone()),
    ];
    let world = World::start(
        fixture,
        abi,
        vec![(marker("alpha"), alpha), (marker("beta"), beta)],
    )
    .await;
    let before = snap(world.source());
    let source_refs_before = git(world.source(), &["for-each-ref"]);

    let observed = {
        async {
            // Rendezvous 1: both children wrote through their tools and are alive.
            tokio::time::timeout(LIMIT, arrive1.wait())
                .await
                .expect("both children reach the first rendezvous");
            let live = checkouts(world.managed());
            assert_eq!(live.len(), 2, "two live checkouts: {live:?}");
            assert_eq!(runs(world.managed()).len(), 1, "one store per wave");
            let co: Vec<Checkout> = live.iter().map(|path| inspect(path)).collect();
            assert_ne!(co[0].path, co[1].path);
            assert_ne!(co[0].admin, co[1].admin, "per-checkout admin identity");
            assert_ne!(co[0].branch, co[1].branch, "one branch per attempt");
            assert_ne!(
                co[0].admin.join("index"),
                co[1].admin.join("index"),
                "one index per checkout"
            );
            for checkout in &co {
                assert_eq!(checkout.head, base_oid, "the pinned baseline OID");
                assert!(
                    checkout.branch.starts_with("rustain/"),
                    "opaque runtime branch: {}",
                    checkout.branch
                );
                assert!(
                    checkout.path.starts_with(world.managed()),
                    "checkout under the managed root"
                );
                assert!(
                    !checkout.path.starts_with(world.source()),
                    "checkout outside the source tree"
                );
                assert!(
                    checkout.path.join(".git").is_file(),
                    "a linked checkout holds a .git pointer file"
                );
                assert!(
                    checkout.admin.starts_with(&checkout.common),
                    "admin record lives in the common directory"
                );
            }
            assert_eq!(co[0].common, co[1].common, "one common directory per run");
            assert!(
                co[0].common.starts_with(world.managed()),
                "common directory is runtime-managed: {}",
                co[0].common.display()
            );
            assert!(
                !co[0].common.starts_with(world.source()),
                "the common directory is not the source repository"
            );
            assert_eq!(
                git(&co[0].common, &["rev-parse", "refs/rustain/base"]),
                base_oid,
                "the store pins the baseline commit"
            );
            // Writes landed in the writer's checkout only.
            let (a, b) = if co[0].path.join("alpha.txt").exists() {
                (&co[0], &co[1])
            } else {
                (&co[1], &co[0])
            };
            assert_eq!(
                read(&a.path, "alpha.txt").as_deref(),
                Some("alpha-write\n"),
                "Write tool lands in its own checkout"
            );
            assert_eq!(
                read(&a.path, "a.txt").as_deref(),
                Some("changed-by-alpha\n")
            );
            assert!(!a.path.join("gone.txt").exists());
            assert_eq!(
                read(&a.path, "newdir/deep/f.txt").as_deref(),
                Some("deep\n")
            );
            assert_eq!(read(&b.path, "beta.txt").as_deref(), Some("beta-write\n"));
            for absent in ["alpha.txt", "alpha-bash.txt", "newdir"] {
                assert!(!b.path.join(absent).exists(), "sibling saw {absent}");
            }
            assert_eq!(read(&b.path, "a.txt").as_deref(), Some("one\n"));
            assert_eq!(read(&a.path, "b.txt").as_deref(), Some("bee\n"));
            assert!(!a.path.join("beta.txt").exists());
            // Source: files, refs, registrations and index untouched.
            assert_eq!(
                snap(world.source()),
                before,
                "source unchanged at rendezvous 1"
            );
            assert_eq!(
                git(world.source(), &["for-each-ref"]),
                source_refs_before,
                "no ref was published into the source repository"
            );
            assert!(
                !git(world.source(), &["branch", "-a", "--list"]).contains("rustain"),
                "no rustain branch in the source"
            );
            let admin_index_before: Vec<Vec<u8>> = co.iter().map(|c| c.index.clone()).collect();
            let admins: Vec<PathBuf> = co.iter().map(|c| c.admin.clone()).collect();
            let commons = co[0].common.clone();
            tokio::time::timeout(LIMIT, release1.wait())
                .await
                .expect("release the first rendezvous");

            // Rendezvous 2: the hostile probes and the git add/commit attempt ran.
            tokio::time::timeout(LIMIT, arrive2.wait())
                .await
                .expect("both children reach the second rendezvous");
            for (admin, before_index) in admins.iter().zip(&admin_index_before) {
                assert_eq!(
                    &std::fs::read(admin.join("index")).expect("admin index"),
                    before_index,
                    "a child cannot stage through its admin index"
                );
                assert!(!admin.join("escape.txt").exists(), "admin dir written");
            }
            for checkout in &co {
                assert_eq!(
                    git(&checkout.path, &["rev-parse", "HEAD"]),
                    base_oid,
                    "a child cannot commit: its branch tip is the baseline"
                );
                assert!(
                    !checkout.path.join("sibling-escape.txt").exists(),
                    "a sibling wrote into this checkout"
                );
            }
            assert!(!commons.join("escape.txt").exists(), "common dir written");
            assert_eq!(
                snap(world.source()),
                before,
                "source unchanged at rendezvous 2"
            );
            for stray in [
                world.source().join("escape.txt"),
                world.source().join("descendant.txt"),
                world.managed().join("escape.txt"),
                world.fixture.root.join("escape.txt"),
            ] {
                assert!(!stray.exists(), "escaped write: {}", stray.display());
            }
            tokio::time::timeout(LIMIT, release2.wait())
                .await
                .expect("release the second rendezvous");
        }
    };
    let (results, ()) = tokio::join!(world.run(vec![spoke("alpha"), spoke("beta")]), observed);
    let results = results.expect("the wave ran");
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|r| matches!(r, SpokeResult::Completed { .. })),
        "both children completed: {results:?}"
    );
    let notices = world.await_notices("cleaned up", 2).await;
    sandbox_free_notice_check(&notices);

    // Two exact patches, one per child, and nothing else.
    let patches = world.patches();
    assert_eq!(
        patches.len(),
        2,
        "one patch artifact per child: {patches:#?}"
    );
    let (alpha_artifact, alpha_patch) = world.patch_containing("alpha.txt");
    let (beta_artifact, beta_patch) = world.patch_containing("beta.txt");
    assert_ne!(alpha_artifact.id, beta_artifact.id);
    for needle in [
        "+alpha-write",
        "alpha-bash.txt",
        "+changed-by-alpha",
        "deleted file mode",
        "newdir/deep/f.txt",
        "+DENIED",
        "+DENIED-DESC",
        "+DENIED-ADMIN",
        "+DENIED-COMMON",
        "+DENIED-SIBLING",
    ] {
        assert!(
            alpha_patch.contains(needle),
            "alpha patch lacks {needle:?}:\n{alpha_patch}\nTOOL RESULTS:\n{}",
            world.provider.dump()
        );
    }
    assert!(
        !alpha_patch.contains("WROTE"),
        "a confined probe wrote outside its checkout:\n{alpha_patch}"
    );
    for needle in ["+beta-write", "+changed-by-beta", "new mode 100755"] {
        assert!(
            beta_patch.contains(needle),
            "beta patch lacks {needle:?}:\n{beta_patch}"
        );
    }
    assert!(!beta_patch.contains("alpha"), "patches stay separate");
    assert!(!alpha_patch.contains("beta"), "patches stay separate");
    assert!(
        !alpha_patch.contains(".rustain") && !beta_patch.contains(".rustain"),
        "no runtime-owned path enters a patch"
    );

    // Released: no checkout, no registration, no runtime branch remains; the
    // source is still exactly what it was before review.
    assert!(checkouts(world.managed()).is_empty(), "checkouts released");
    for run in runs(world.managed()) {
        let store = run.join("repo.git");
        assert_eq!(
            git(&store, &["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1,
            "only the bare store itself stays registered"
        );
        assert!(
            !git(&store, &["branch", "--list"]).contains("rustain/"),
            "attempt branches are deleted on release"
        );
    }
    assert_eq!(
        snap(world.source()),
        before,
        "source unchanged until review"
    );

    // A concurrent, unrelated edit made by the parent after capture must survive
    // the approved apply.
    write_file(world.source(), "keep.txt", "parent-concurrent\n");
    // Approved apply of both patches (they touch disjoint paths).
    let reviewed_alpha = world.review(&alpha_artifact, ReviewVerdict::Approved).await;
    world
        .apply(&reviewed_alpha)
        .await
        .expect("alpha patch applies");
    let reviewed_beta = world.review(&beta_artifact, ReviewVerdict::Approved).await;
    world
        .apply(&reviewed_beta)
        .await
        .expect("beta patch applies");
    let source = world.source();
    assert_eq!(read(source, "a.txt").as_deref(), Some("changed-by-alpha\n"));
    assert_eq!(read(source, "alpha.txt").as_deref(), Some("alpha-write\n"));
    assert_eq!(
        read(source, "alpha-bash.txt").as_deref(),
        Some("alpha-bash\n")
    );
    assert_eq!(read(source, "newdir/deep/f.txt").as_deref(), Some("deep\n"));
    assert!(!source.join("gone.txt").exists(), "the delete was applied");
    assert_eq!(read(source, "b.txt").as_deref(), Some("changed-by-beta\n"));
    assert_eq!(read(source, "beta.txt").as_deref(), Some("beta-write\n"));
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(source.join("tool.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert!(mode & 0o100 != 0, "the mode change was applied");
    }
    assert_eq!(
        git(source, &["rev-parse", "HEAD"]),
        base_oid,
        "no commit was made"
    );
    assert_eq!(
        git(source, &["for-each-ref"]),
        source_refs_before,
        "no ref changed by applying"
    );
    assert_eq!(
        read(source, "keep.txt").as_deref(),
        Some("parent-concurrent\n"),
        "an unrelated edit made after capture survives the approved apply"
    );
}

/// AC3: every kind of change is captured against the start OID and applies back
/// to exactly the child's tree (rename = delete + add, empty file, no trailing
/// newline, nested new directory).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_change_kinds_round_trip_through_the_patch_to_the_source() {
    let Some(abi) = landlock("ac3_change_kinds_round_trip") else {
        return;
    };
    let fixture = Fixture::repo();
    let script = vec![Step::Tools(vec![
        bash(
            "mv a.txt renamed.txt && : > empty.txt && printf 'x' > noeol.txt \
             && mkdir -p deep/er && printf 'nested\\n' > deep/er/n.txt \
             && rm -r dir && printf 'rewritten\\n' > keep.txt",
        ),
        write_tool("written.txt", "via-write-tool\n"),
    ])];
    let world = World::start(fixture, abi, vec![(marker("kinds"), script)]).await;
    let before = snap(world.source());
    let results = world.run(vec![spoke("kinds")]).await.expect("wave");
    assert!(
        matches!(results[0], SpokeResult::Completed { .. }),
        "{results:?}"
    );
    world.await_notices("cleaned up", 1).await;
    let (artifact, patch) = world.patch_containing("noeol.txt");
    for needle in [
        "empty.txt",
        "+x",
        "No newline at end of file",
        "deep/er/n.txt",
        "deleted file mode",
        "+rewritten",
        "+via-write-tool",
    ] {
        assert!(patch.contains(needle), "patch lacks {needle:?}:\n{patch}");
    }
    // Renames are disabled in the capture: a move is a delete plus an add.
    assert!(
        !patch.contains("rename from"),
        "renames are not used:\n{patch}"
    );
    assert_eq!(
        snap(world.source()),
        before,
        "source unchanged until review"
    );
    let reviewed = world.review(&artifact, ReviewVerdict::Approved).await;
    world
        .apply(&reviewed)
        .await
        .expect("approved patch applies");
    let source = world.source();
    assert!(!source.join("a.txt").exists());
    assert_eq!(read(source, "renamed.txt").as_deref(), Some("one\n"));
    assert_eq!(read(source, "empty.txt").as_deref(), Some(""));
    assert_eq!(read(source, "noeol.txt").as_deref(), Some("x"));
    assert_eq!(read(source, "deep/er/n.txt").as_deref(), Some("nested\n"));
    assert!(!source.join("dir").exists(), "directory content deleted");
    assert_eq!(read(source, "keep.txt").as_deref(), Some("rewritten\n"));
    assert_eq!(
        read(source, "written.txt").as_deref(),
        Some("via-write-tool\n")
    );
    assert_eq!(
        read(source, "b.txt").as_deref(),
        Some("bee\n"),
        "untouched file kept"
    );
}

// ─────────────────────── AC1: refusals before any dispatch ───────────────────────

/// A fixture the launch must refuse: no provider request, nothing allocated,
/// the source untouched, and the launching result is a failure.
async fn refused_before_dispatch(test: &str, fixture: Fixture) {
    let Some(abi) = landlock(test) else {
        return;
    };
    let script = vec![Step::Tools(vec![write_tool("never.txt", "never\n")])];
    let world = World::start(fixture, abi, vec![(marker("refused"), script)]).await;
    let before = snap(world.source());
    let outcome = world.run(vec![spoke("refused")]).await;
    if let Ok(results) = &outcome {
        assert!(
            results.iter().all(outcome_is_failed),
            "a refused launch is reported as a failure, never a success: {results:?}"
        );
    }
    assert_eq!(
        world.provider_requests(),
        0,
        "refusal happens before any provider request ({outcome:?})"
    );
    assert!(
        runs(world.managed()).is_empty(),
        "a refused launch allocated a run: {:?}",
        runs(world.managed())
    );
    assert!(checkouts(world.managed()).is_empty());
    assert!(world.patches().is_empty(), "no patch for a refused launch");
    assert_eq!(snap(world.source()), before, "the source is untouched");
    assert!(!world.source().join("never.txt").exists());
}

/// AC1: dirty tracked file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_dirty_parent_is_refused_before_dispatch() {
    let fixture = Fixture::new(|source| {
        init_repo(source);
        write_file(source, "a.txt", "dirty\n");
    });
    refused_before_dispatch("ac1_dirty_parent", fixture).await;
}

/// AC1: a change staged in the index but not yet committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_staged_only_change_is_refused_before_dispatch() {
    let fixture = Fixture::new(|source| {
        init_repo(source);
        write_file(source, "a.txt", "staged\n");
        git(source, &["add", "a.txt"]);
    });
    refused_before_dispatch("ac1_staged_only", fixture).await;
}

/// AC1: an untracked file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_untracked_input_is_refused_before_dispatch() {
    let fixture = Fixture::new(|source| {
        init_repo(source);
        write_file(source, "untracked.txt", "u\n");
    });
    refused_before_dispatch("ac1_untracked", fixture).await;
}

/// AC1: a repository with no commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_unborn_repository_is_refused_before_dispatch() {
    let fixture = Fixture::new(|source| {
        git(source, &["init", "--quiet"]);
    });
    refused_before_dispatch("ac1_unborn", fixture).await;
}

/// AC1: a directory that is not a Git repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_non_git_directory_is_refused_before_dispatch() {
    let fixture = Fixture::new(seed_files);
    refused_before_dispatch("ac1_non_git", fixture).await;
}

/// AC1: an index flag that hides edits from `status`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_assume_unchanged_flag_is_refused_before_dispatch() {
    let fixture = Fixture::new(|source| {
        init_repo(source);
        git(source, &["update-index", "--assume-unchanged", "a.txt"]);
    });
    refused_before_dispatch("ac1_assume_unchanged", fixture).await;
}

/// AC1: the workspace is a subdirectory of a repository, not its root.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_workspace_that_is_not_the_repository_root_is_refused_before_dispatch() {
    let fixture = Fixture::new(|source| {
        let parent = source.parent().expect("parent");
        git(parent, &["init", "--quiet"]);
        seed_files(source);
        git(parent, &["add", "-A"]);
        git(parent, &["commit", "--quiet", "-m", "base"]);
    });
    refused_before_dispatch("ac1_not_repo_root", fixture).await;
}

// ───────────────────── AC3: capture failure and empty diff ─────────────────────

/// One failing child beside one healthy sibling in the same wave.
struct FailCase {
    test: &'static str,
    /// Shell run by the failing child inside its checkout.
    command: String,
    /// Text the launching surface's warning must carry (the reason).
    reason: &'static str,
    /// A path that must still exist in the retained checkout.
    kept: &'static str,
}

async fn capture_failure(case: FailCase) {
    let Some(abi) = landlock(case.test) else {
        return;
    };
    let fixture = Fixture::repo();
    let bad = vec![Step::Tools(vec![bash(&case.command)])];
    let good = vec![Step::Tools(vec![write_tool("good.txt", "good\n")])];
    let world = World::start(
        fixture,
        abi,
        vec![(marker("bad"), bad), (marker("good"), good)],
    )
    .await;
    let before = snap(world.source());
    let results = world
        .run(vec![spoke("bad"), spoke("good")])
        .await
        .expect("a capture failure is a per-spoke outcome, never a wave abort");
    assert!(
        outcome_is_failed(&results[0]),
        "{}: a capture failure must be reported as a failure, not as success: {results:?}",
        case.test
    );
    assert!(
        matches!(results[1], SpokeResult::Completed { .. }),
        "{}: the sibling is unaffected: {results:?}",
        case.test
    );

    // The launching surface is told, with the reason, that the checkout is kept.
    let notices = world.await_notices("could not be captured", 1).await;
    let warning = notices
        .iter()
        .find(|n| n.contains("could not be captured"))
        .expect("capture warning");
    assert!(
        warning.contains(case.reason),
        "{}: warning lacks reason {:?}: {warning}",
        case.test,
        case.reason
    );
    assert!(warning.contains("retained"), "{warning}");
    world.await_notices("cleaned up", 1).await;

    // No patch for the failed child, whatever the diff would have looked like.
    let patches = world.patches();
    assert_eq!(
        patches.len(),
        1,
        "only the healthy sibling has a patch: {patches:#?}"
    );
    assert!(patches[0].1.contains("good.txt"));

    // The failed child's checkout, registration and branch are all still there.
    let kept = checkouts(world.managed());
    assert_eq!(
        kept.len(),
        1,
        "exactly the failed checkout remains: {kept:?}"
    );
    assert!(
        kept[0].join(case.kept).exists(),
        "{}: the retained checkout lost its content ({})",
        case.test,
        case.kept
    );
    let run = &runs(world.managed())[0];
    let store = run.join("repo.git");
    let store_admin = store
        .join("worktrees")
        .join(kept[0].file_name().expect("checkout name"));
    assert!(
        store_admin.join("gitdir").exists(),
        "the retained checkout keeps its admin registration: {}",
        store_admin.display()
    );
    assert_eq!(
        git(&store, &["branch", "--list"])
            .lines()
            .filter(|l| l.contains("rustain/"))
            .count(),
        1,
        "the retained attempt keeps its branch"
    );
    assert!(
        std::fs::read_dir(run.join("state"))
            .expect("state dir")
            .count()
            >= 1,
        "an unreleased attempt stays recorded"
    );
    assert_eq!(snap(world.source()), before, "the source is untouched");
}

/// AC3: a `.git` pointer rewritten to the source repository's directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_a_rewritten_git_pointer_fails_capture_and_keeps_the_checkout() {
    let Some(abi) = landlock("ac3_rewritten_git_pointer") else {
        return;
    };
    let fixture = Fixture::repo();
    let command = format!(
        "printf 'gitdir: {}/.git\\n' > .git; printf 'x\\n' > a.txt",
        fixture.source.display()
    );
    let bad = vec![Step::Tools(vec![bash(&command)])];
    let world = World::start(fixture, abi, vec![(marker("bad"), bad)]).await;
    let before = snap(world.source());
    let results = world.run(vec![spoke("bad")]).await.expect("wave");
    assert!(
        outcome_is_failed(&results[0]),
        "a changed .git pointer is rejected at capture, never an empty-patch success: {results:?}"
    );
    let notices = world.await_notices("could not be captured", 1).await;
    assert!(
        notices.iter().any(|n| n.contains(".git pointer")),
        "the reason names the pointer: {notices:#?}"
    );
    assert!(world.patches().is_empty(), "no patch artifact exists");
    let kept = checkouts(world.managed());
    assert_eq!(kept.len(), 1, "checkout retained: {kept:?}");
    assert_eq!(
        read(&kept[0], "a.txt").as_deref(),
        Some("x\n"),
        "the child's change is recoverable"
    );
    assert_eq!(
        snap(world.source()),
        before,
        "source index, refs and files untouched"
    );
}

/// AC3: the `.git` pointer deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_a_removed_git_pointer_fails_capture() {
    capture_failure(FailCase {
        test: "ac3_removed_git_pointer",
        command: "rm -f .git; printf 'x\\n' > a.txt".into(),
        reason: ".git pointer",
        kept: "a.txt",
    })
    .await;
}

/// AC3: binary content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_a_binary_change_fails_capture() {
    capture_failure(FailCase {
        test: "ac3_binary_change",
        command: "printf '\\000\\001\\002\\377' > blob.bin".into(),
        reason: "binary",
        kept: "blob.bin",
    })
    .await;
}

/// AC3: an embedded repository (gitlink) the patch cannot represent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_a_gitlink_change_fails_capture() {
    capture_failure(FailCase {
        test: "ac3_gitlink_change",
        command: "git init -q sub && git -C sub -c user.name=a -c user.email=a@example.invalid \
                  commit -q --allow-empty -m inner && printf 'x\\n' > a.txt"
            .into(),
        reason: "gitlink",
        kept: "sub",
    })
    .await;
}

/// AC3: a path with a `.git` component must be rejected, not silently dropped
/// from an otherwise non-empty patch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_a_nested_git_directory_is_rejected_not_dropped() {
    capture_failure(FailCase {
        test: "ac3_nested_git_directory",
        command: "mkdir -p nested/.git && printf 'x\\n' > nested/.git/config \
                  && printf 'edited\\n' > a.txt"
            .into(),
        reason: "administrative path",
        kept: "nested/.git/config",
    })
    .await;
}

/// AC3: only ignored output (an empty patch that must not read as success).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_ignored_only_output_fails_capture() {
    capture_failure(FailCase {
        test: "ac3_ignored_only",
        command: "mkdir out && printf 'built\\n' > out/x".into(),
        reason: "ignored output",
        kept: "out/x",
    })
    .await;
}

/// AC3: ignored output beside a tracked edit fails too (never exported partly).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_ignored_output_beside_a_tracked_edit_fails_capture() {
    capture_failure(FailCase {
        test: "ac3_ignored_beside_tracked",
        command: "mkdir out && printf 'built\\n' > out/x && printf 'edited\\n' > a.txt".into(),
        reason: "ignored output",
        kept: "out/x",
    })
    .await;
}

/// AC3: a child that changes nothing yields an explicitly released empty diff:
/// no artifact, the checkout is removed, and the result is not a failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_an_empty_diff_is_released_explicitly() {
    let Some(abi) = landlock("ac3_empty_diff") else {
        return;
    };
    let fixture = Fixture::repo();
    let script = vec![Step::Tools(vec![bash("cat a.txt > /dev/null; true")])];
    let world = World::start(fixture, abi, vec![(marker("idle"), script)]).await;
    let before = snap(world.source());
    let results = world.run(vec![spoke("idle")]).await.expect("wave");
    assert!(
        !matches!(
            results[0],
            SpokeResult::Failed { .. } | SpokeResult::Cancelled
        ),
        "an empty change is not a failure: {results:?}"
    );
    let notices = world.await_notices("cleaned up", 1).await;
    assert!(
        !notices.iter().any(|n| n.contains("could not be captured")),
        "an empty diff is not a capture failure: {notices:#?}"
    );
    assert!(world.patches().is_empty(), "an empty diff offers no patch");
    assert!(
        checkouts(world.managed()).is_empty(),
        "the empty checkout was released"
    );
    for run in runs(world.managed()) {
        assert!(
            !git(&run.join("repo.git"), &["branch", "--list"]).contains("rustain/"),
            "its branch was deleted"
        );
    }
    assert_eq!(snap(world.source()), before);
}

/// AC4: a CANCELLED attempt (here with a change in flight) settles once: when its
/// processes have stopped no checkout, branch or unreleased marker of it remains,
/// and the source is untouched. (The change is discarded, never offered: the
/// attempt did not complete.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac4_a_cancelled_worktree_attempt_leaves_no_checkout_branch_or_marker() {
    let Some(abi) = landlock("ac4_cancelled_attempt") else {
        return;
    };
    let fixture = Fixture::repo();
    let (arrive, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let script = vec![
        Step::Tools(vec![bash("echo partial > partial.txt")]),
        Step::Meet(arrive.clone(), release),
    ];
    let world = World::start(fixture, abi, vec![(marker("held"), script)]).await;
    let before = snap(world.source());
    let cancel = CancellationToken::new();
    let (results, ()) = tokio::join!(
        world.run_cancellable(vec![spoke("held")], cancel.clone()),
        async {
            tokio::time::timeout(LIMIT, arrive.wait())
                .await
                .expect("the child reaches its held request");
            assert_eq!(checkouts(world.managed()).len(), 1, "one live checkout");
            cancel.cancel();
        }
    );
    let results = results.expect("the cancelled wave reports");
    assert!(
        matches!(results[0], SpokeResult::Cancelled),
        "cancelled: {results:?}"
    );
    // Cleanup removes the checkout first and the branch and registration after it: wait for
    // all three, then name whichever is left.
    let has_branch =
        |run: &Path| git(&run.join("repo.git"), &["branch", "--list"]).contains("rustain/");
    let is_registered =
        |run: &Path| git(&run.join("repo.git"), &["worktree", "list"]).contains("rustain");
    let deadline = tokio::time::Instant::now() + LIMIT;
    while (!checkouts(world.managed()).is_empty()
        || runs(world.managed())
            .iter()
            .any(|run| has_branch(run) || is_registered(run)))
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        checkouts(world.managed()).is_empty(),
        "no checkout remains: {:?}",
        checkouts(world.managed())
    );
    for run in runs(world.managed()) {
        assert!(!has_branch(&run), "its branch was deleted");
        assert!(!is_registered(&run), "its registration was removed");
    }
    assert_eq!(snap(world.source()), before, "the source never changed");
}

// ─────────────────────────── AC3: discard / conflict / apply ───────────────────────────

/// AC3: through the real review store, a rejected patch never applies, a
/// conflicting approved patch is refused without touching the source, and the
/// same patch applies once the conflict is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac3_discard_conflict_and_approved_apply_through_the_review_store() {
    let Some(abi) = landlock("ac3_discard_conflict_apply") else {
        return;
    };
    let fixture = Fixture::repo();
    let discard = vec![Step::Tools(vec![bash("printf 'discarded\\n' > b.txt")])];
    let keep = vec![Step::Tools(vec![bash("printf 'two\\n' > a.txt")])];
    let world = World::start(
        fixture,
        abi,
        vec![(marker("discard"), discard), (marker("keep"), keep)],
    )
    .await;
    let before = snap(world.source());
    let results = world
        .run(vec![spoke("discard"), spoke("keep")])
        .await
        .expect("wave");
    assert!(
        results
            .iter()
            .all(|r| matches!(r, SpokeResult::Completed { .. })),
        "{results:?}"
    );
    world.await_notices("cleaned up", 2).await;
    assert_eq!(
        snap(world.source()),
        before,
        "nothing applied before review"
    );
    let (discard_artifact, discard_patch) = world.patch_containing("discarded");
    let (keep_artifact, keep_patch) = world.patch_containing("+two");
    assert!(!discard_patch.contains("two") && !keep_patch.contains("discarded"));

    // Discard: a rejection never reaches the source.
    let rejected = world
        .review(&discard_artifact, ReviewVerdict::Rejected)
        .await;
    let refusal = world.apply(&rejected).await;
    assert!(
        matches!(refusal, Err(MergeBackError::ReviewRequired)),
        "a rejected patch must not apply: {refusal:?}"
    );
    assert_eq!(
        snap(world.source()),
        before,
        "a discarded patch changes nothing"
    );

    // Conflict: the parent edits the same line after the child started.
    write_file(world.source(), "a.txt", "parent-edit\n");
    let dirty = snap(world.source());
    let approved = world.review(&keep_artifact, ReviewVerdict::Approved).await;
    let conflict = world.apply(&approved).await;
    assert!(
        matches!(conflict, Err(MergeBackError::Conflict(_))),
        "a conflicting patch is refused, not forced: {conflict:?}"
    );
    assert_eq!(
        snap(world.source()),
        dirty,
        "a refused apply leaves the source exactly as it was"
    );

    // Approved apply once the conflict is resolved by the parent.
    write_file(world.source(), "a.txt", "one\n");
    // A concurrent user edit outside the patch.
    write_file(world.source(), "user-notes.txt", "mine\n");
    world
        .apply(&approved)
        .await
        .expect("the approved patch applies");
    assert_eq!(read(world.source(), "a.txt").as_deref(), Some("two\n"));
    assert_eq!(
        read(world.source(), "user-notes.txt").as_deref(),
        Some("mine\n"),
        "an edit outside the patch survives the apply"
    );
    assert_eq!(
        read(world.source(), "b.txt").as_deref(),
        Some("bee\n"),
        "the discarded child's change never arrived"
    );
}

/// AC1 (nested): a later grandchild starts from its immediate parent's pinned
/// baseline even after the source repository moved on to a different clean
/// commit. (A declarative coordinator never calls the model, so the only
/// deterministic hold is the first grandchild; the second starts after it.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac1_a_nested_child_starts_from_its_parents_pinned_baseline_not_the_moved_source() {
    let Some(abi) = landlock("ac1_nested_pinned_baseline") else {
        return;
    };
    let fixture = Fixture::repo();
    let base_oid = git(&fixture.source, &["rev-parse", "HEAD"]);
    let (arrive, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let first = vec![
        Step::Tools(vec![bash("git rev-parse HEAD > head1.txt")]),
        Step::Meet(arrive.clone(), release.clone()),
    ];
    // The wave runs its grandchildren one at a time (concurrency 1), in either
    // order: both scripts are the same shape, so whichever starts first
    // rendezvouses with the test while the other has not started.
    let second = vec![
        Step::Tools(vec![bash("git rev-parse HEAD > head2.txt")]),
        Step::Meet(arrive.clone(), release.clone()),
    ];
    let world = World::start(
        fixture,
        abi,
        vec![(marker("first"), first), (marker("second"), second)],
    )
    .await;
    let mut coord = spoke("coord");
    coord.role = SpokeRole::Coordinator {
        grandchildren: vec![spoke("first"), spoke("second")].into_boxed_slice(),
        concurrency: 1,
        wait_policy: WaitPolicy::All,
    };
    let moved = async {
        tokio::time::timeout(LIMIT, arrive.wait())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "the first grandchild never reached its rendezvous: requests={} notices={:#?} results={}",
                    world.provider.requests(),
                    world.drain_notices(),
                    world.provider.dump()
                )
            });
        let started = ["first", "second"]
            .iter()
            .filter(|name| world.provider.first_seen(&marker(name)))
            .count();
        assert_eq!(
            started, 1,
            "exactly one grandchild started before the source moved"
        );
        write_file(world.source(), "later.txt", "later\n");
        git(world.source(), &["add", "-A"]);
        git(world.source(), &["commit", "--quiet", "-m", "later"]);
        let moved_oid = git(world.source(), &["rev-parse", "HEAD"]);
        assert_ne!(
            moved_oid, base_oid,
            "the source moved to a different clean commit"
        );
        tokio::time::timeout(LIMIT, release.wait())
            .await
            .expect("release the first grandchild");
        // The grandchild that ran second rendezvouses after the move.
        tokio::time::timeout(LIMIT, arrive.wait())
            .await
            .expect("the second grandchild reaches its rendezvous");
        tokio::time::timeout(LIMIT, release.wait())
            .await
            .expect("release the second grandchild");
        moved_oid
    };
    let (results, moved_oid) = tokio::join!(world.run(vec![coord]), moved);
    let results = results.expect("the nested wave ran");
    assert!(
        !world.provider.first_seen(&marker("coord")),
        "a pure coordinator made no provider request, so it ran no tool and wrote nothing"
    );
    assert!(
        !results.iter().any(outcome_is_failed),
        "nested run completed: {results:?}"
    );
    for name in ["head1.txt", "head2.txt"] {
        let (_, patch) = world.patch_containing(name);
        assert!(
            patch.contains(&format!("+{base_oid}")),
            "{name}: the grandchild's HEAD is the parent's pinned baseline:\n{patch}"
        );
        assert!(
            !patch.contains(&moved_oid),
            "{name}: the grandchild must not see the moved source commit:\n{patch}"
        );
    }
}

/// AC4 (reachable part): a fresh launcher recovering a run whose owner is gone
/// never deletes an unreleased checkout or an entry it cannot identify, twice.
/// Barrier-driven interruption at allocation / registration / handoff /
/// partial-removal boundaries needs seams the public API does not expose.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ac4_a_fresh_launcher_preserves_unreleased_and_unidentified_entries_twice() {
    let Some(abi) = landlock("ac4_fresh_launcher_recovery") else {
        return;
    };
    let fixture = Fixture::repo();
    let keep = fixture.keepalive();
    let managed = fixture.managed.clone();
    let runner_dir = fixture.runner_dir.clone();
    let bad = vec![Step::Tools(vec![bash(
        "printf '\\000\\001\\377' > blob.bin",
    )])];
    let world = World::start(fixture, abi, vec![(marker("bad"), bad)]).await;
    let results = world.run(vec![spoke("bad")]).await.expect("wave");
    assert!(outcome_is_failed(&results[0]), "{results:?}");
    world.await_notices("could not be captured", 1).await;
    let runs_now = runs(&managed);
    assert_eq!(runs_now.len(), 1);
    let run = runs_now[0].clone();
    let retained = checkouts(&managed);
    assert_eq!(retained.len(), 1, "the failed capture is retained");
    let blob = std::fs::read(retained[0].join("blob.bin")).expect("retained bytes");
    let store = run.join("repo.git");
    let refs_before = git(&store, &["for-each-ref"]);
    let worktrees_before = git(&store, &["worktree", "list", "--porcelain"]);
    // Decoys: a copied marker (another run's intent) and a non-run directory.
    let copied = managed.join("run-0123456789abcdef");
    std::fs::create_dir_all(&copied).expect("decoy");
    std::fs::copy(run.join("intent.json"), copied.join("intent.json")).expect("copy marker");
    std::fs::write(copied.join("owner.lock"), "1\n").expect("decoy lock");
    let stranger = managed.join("not-a-run");
    std::fs::create_dir_all(&stranger).expect("stranger");
    std::fs::write(stranger.join("note.txt"), "mine\n").expect("stranger file");

    // The owning launcher goes away; a fresh one recovers the same root.
    drop(world);
    let session = Arc::new(
        LandlockSandbox::new(abi, Vec::new(), std::slice::from_ref(&runner_dir))
            .expect("session sandbox"),
    ) as Arc<dyn SandboxManager>;
    let fresh = GitWorktreeIsolationProvider::with_sandbox(managed.clone(), session);
    let deadline = tokio::time::Instant::now() + LIMIT;
    let first = loop {
        let report = fresh.recover().await.expect("recovery pass");
        if report.preserved_live == 0 || tokio::time::Instant::now() >= deadline {
            break report;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let second = fresh.recover().await.expect("second recovery pass");
    for report in [&first, &second] {
        assert!(
            report.removed.is_empty(),
            "nothing may be deleted: {report:?}"
        );
        assert!(
            report.quarantined.contains(&run),
            "the unreleased run is quarantined, not removed: {report:?}"
        );
    }
    assert_eq!(first.quarantined, second.quarantined, "idempotent");
    assert_eq!(first.ambiguous, second.ambiguous, "idempotent");
    assert_eq!(
        std::fs::read(retained[0].join("blob.bin")).expect("retained bytes"),
        blob,
        "the retained artifact is byte-identical"
    );
    assert_eq!(
        git(&store, &["for-each-ref"]),
        refs_before,
        "refs unchanged"
    );
    assert_eq!(
        git(&store, &["worktree", "list", "--porcelain"]),
        worktrees_before,
        "registrations unchanged"
    );
    assert!(copied.exists(), "a copied marker never authorises deletion");
    assert!(
        stranger.join("note.txt").exists(),
        "non-run entries survive"
    );
    drop(keep);
}
