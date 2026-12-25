#![cfg(all(target_os = "linux", feature = "sandbox"))]
//! Story 24.5 — the ACP client role, witnessed through the real production pieces.
//!
//! Wiring: the operator's `/fanout` grammar (`parse_fanout` / `to_request`) builds the wave;
//! `spawn_wave_run` (the spawn-and-publish core of the `/fanout` front door) runs it on a real
//! [`ForkJoinExecutor`], which launches each spoke through the real
//! [`InProcessSubagentRunner`] (delegation under the live coordinator grant, fan-out slot,
//! git-worktree checkout, registry, status bridge, settlement). An external spoke then runs
//! the real client: a confined process started from the operator's trusted `acp-agents.toml`
//! under a real Landlock session sandbox, driven over stdio by the pinned SDK, with every
//! callback answered by the local broker through the child's own scheduler, approval runtime
//! and sandboxed tools. The peer is the `acp-fixture-peer` test binary (SDK-based, so evidence
//! of the client's behaviour against a real process, not independent interop evidence).
//!
//! Everything lives under `/tmp` (the registry's trust walk rejects group-writable ancestors,
//! which the shared build volume is), and every wait is a state poll with a hard deadline.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use rustain::adapters::acp_client::ExternalAgents;
use rustain::adapters::artifact::FileSystemArtifactStore;
use rustain::adapters::authority::InProcessAuthorityProvider;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::isolation::GitWorktreeIsolationProvider;
use rustain::adapters::merge_back::GitPatchApplier;
use rustain::adapters::noop::NoOpApprovalPersistence;
use rustain::adapters::sandbox::NoOpSandbox;
use rustain::adapters::sandbox::landlock::{LandlockSandbox, require_landlock};

/// Counts the bytes each thread allocates, so a test can bound one call's memory.
struct CountingAllocator;

thread_local! {
    static ALLOCATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// SAFETY: defers every operation to the system allocator; the counter is a const-initialised
// thread local that never allocates.
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let _ = ALLOCATED.try_with(|c| c.set(c.get() + layout.size()));
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATED.try_with(|c| c.set(c.get() + new_size));
        unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: CountingAllocator = CountingAllocator;
use rustain::adapters::security_adapter::SecurityAdapter;
use rustain::adapters::subagent::InProcessSubagentRunner;
use rustain::adapters::toolset_adapter::ToolSetAdapter;
use rustain::domain::clock::{Clock, SystemClock};
use rustain::domain::errors::ProviderError;
use rustain::domain::events::AppEvent;
use rustain::domain::models::capability_token::{
    R1_CHILD_BUDGET, R1_GATE_TOKEN_BUDGET, R1_SYNTHESIS_RESERVE,
};
use rustain::domain::models::orchestration::{SpokeResult, SpokeRole, SpokeSpec};
use rustain::domain::models::{
    AgentId, AutoApprovePolicy, Budget, CapabilityToken, CompletionOptions, Message,
    ModelDescriptor, ModelTier, PermissionMode, SandboxPolicy, StopReason, StreamChunk,
    SubagentError, ToolPolicy,
};
use rustain::domain::models::{
    ArtifactKind, EvidenceArtifact, EvidenceArtifactDraft, HostBinding, PermissionResolution,
};
use rustain::domain::ports::{ArtifactError, ArtifactStore};
use rustain::domain::ports::{
    ForkJoinRequest, Orchestrator, ProbeOutcome, SandboxManager, SecurityPort, StoragePort,
    StreamingProvider, SubagentRunner, ToolSetPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::authority_ledger::AuthorityLedger;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::orchestrator::{ForkJoinExecutor, PatchMergeBack};
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::subagent::{NodeJournal, NodeTree, SubagentSpool};

// The confined workspace worker re-executes THIS executable with a private argv shape; the
// product `main` dispatches it before anything else, so the test binary must too. An
// `.init_array` entry runs before the libtest `main`.
extern "C" fn worker_entry() {
    if rustain::adapters::workspace_worker::is_worker_invocation() {
        let code = i32::from(rustain::adapters::workspace_worker::run_worker().is_err());
        std::process::exit(code);
    }
}

#[used]
#[unsafe(link_section = ".init_array")]
static WORKER_ENTRY: extern "C" fn() = worker_entry;

/// Hard cap on every wait.
const LIMIT: Duration = Duration::from_secs(60);

fn fixture_peer() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_acp-fixture-peer"))
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=w245",
            "-c",
            "user.email=w245@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// One registered external agent.
#[derive(Clone)]
struct Profile {
    name: &'static str,
    args: Vec<String>,
    env: Vec<(&'static str, &'static str)>,
    read: Vec<PathBuf>,
    fs_read: bool,
    fs_write: bool,
    terminal: bool,
    runtime_secs: Option<u64>,
    teardown_secs: Option<u64>,
}

impl Profile {
    fn new(name: &'static str, args: &[&str]) -> Self {
        Self {
            name,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            env: Vec::new(),
            read: Vec::new(),
            fs_read: false,
            fs_write: false,
            terminal: false,
            runtime_secs: None,
            teardown_secs: None,
        }
    }

    fn toml(&self, exe: &Path) -> String {
        let q = |s: &str| format!("{s:?}");
        let mut read = vec![q("/usr/lib")];
        read.extend(self.read.iter().map(|p| q(&p.to_string_lossy())));
        let mut out = format!(
            "[[agent]]\nname = {}\ncommand = {}\nargs = [{}]\nread_paths = [{}]\nfs_read = {}\nfs_write = {}\nterminal = {}\n",
            q(self.name),
            q(&exe.to_string_lossy()),
            self.args
                .iter()
                .map(|a| q(a))
                .collect::<Vec<_>>()
                .join(", "),
            read.join(", "),
            self.fs_read,
            self.fs_write,
            self.terminal,
        );
        if !self.env.is_empty() {
            out.push_str(&format!(
                "env = {{ {} }}\n",
                self.env
                    .iter()
                    .map(|(k, v)| format!("{k} = {}", q(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(secs) = self.runtime_secs {
            out.push_str(&format!("max_runtime_secs = {secs}\n"));
        }
        if let Some(secs) = self.teardown_secs {
            out.push_str(&format!("teardown_secs = {secs}\n"));
        }
        out
    }
}

/// A local (in-process) spoke's model: one text and a clean end.
struct LocalModel;

#[async_trait]
impl StreamingProvider for LocalModel {
    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        Ok(Box::pin(futures::stream::iter(vec![
            StreamChunk::Text {
                content: "LOCAL-RESULT-MARKER".into(),
                parent_tool_use_id: None,
            },
            StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            },
        ])))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "local-24-5".into()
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

/// The real filesystem artifact store, remembering every artifact it stored so a test can
/// read the exact patch bytes the review store holds.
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

#[allow(dead_code)]
struct World {
    tmp: Arc<tempfile::TempDir>,
    review_dir: PathBuf,
    data_dir: PathBuf,
    source: PathBuf,
    spool_dir: PathBuf,
    fence: PathBuf,
    sessions_dir: PathBuf,
    scratch: PathBuf,
    executor: Arc<ForkJoinExecutor>,
    runner: Arc<InProcessSubagentRunner>,
    agents: Arc<ExternalAgents>,
    root: CapabilityToken,
    store: Arc<RecordingStore>,
    registry: Arc<NodeTree>,
    ledger: Arc<AuthorityLedger>,
    approval: Arc<ApprovalRuntime>,
    bus: Arc<EventBus>,
    events: parking_lot::Mutex<mpsc::UnboundedReceiver<AppEvent>>,
    notices: parking_lot::Mutex<Vec<String>>,
}

fn landlock(test: &str) -> Option<u32> {
    // The external-agent ruleset needs the scoping ABI; with RUSTAIN_REQUIRE_LANDLOCK=1 a host
    // below it fails here instead of skipping.
    if !require_landlock(test, rustain::adapters::sandbox::landlock::SCOPE_ABI) {
        return None;
    }
    Some(LandlockSandbox::probe().expect("probe after require_landlock"))
}

struct Options {
    policy: AutoApprovePolicy,
    approval_wait: Duration,
    /// The coordinator's finite grant; `None` is the default R1 root.
    root_budget: Option<Budget>,
    /// The session sandbox is a real enforcing one unless a test asks for the no-op manager.
    enforcing: bool,
    mode: PermissionMode,
    /// Persistent session storage with the work record on (the dispatch-task admitter bound).
    record: bool,
    /// The coordinator authority is the production startup's verified, journaled one.
    durable: bool,
    /// The session's own sandbox policy leaves the network open (a peer's terminal must
    /// still have none).
    network: bool,
    /// The child's tool set is an ordinary one: it does not itself reap descendants.
    plain_tools: bool,
    /// Seed files for the whole-file read bounds.
    big_files: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            policy: AutoApprovePolicy::Allow,
            approval_wait: Duration::from_secs(30),
            root_budget: None,
            enforcing: true,
            mode: PermissionMode::Normal,
            record: false,
            durable: false,
            network: false,
            plain_tools: false,
            big_files: false,
        }
    }
}

/// The coordinator grant that funds a wave of `spokes` spoke gates plus the synthesis floor
/// and exactly `children` child reservations.
fn funded_for(spokes: u64, children: u64) -> Budget {
    Budget {
        requests: R1_SYNTHESIS_RESERVE.requests
            + spokes * R1_GATE_TOKEN_BUDGET.requests
            + children * R1_CHILD_BUDGET.requests,
        cost_micros: R1_SYNTHESIS_RESERVE.cost_micros
            + spokes * R1_GATE_TOKEN_BUDGET.cost_micros
            + children * R1_CHILD_BUDGET.cost_micros,
    }
}

impl World {
    async fn start(abi: u32, profiles: &[Profile], options: Options) -> Arc<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::Builder::new()
            .prefix("acp245-")
            .tempdir_in("/tmp")
            .expect("tempdir");
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let mk = |name: &str| {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            dir
        };
        let (source, managed, runner_dir, config, bin, fence, scratch) = (
            mk("source"),
            base.join("managed"),
            mk("runner"),
            mk("config"),
            mk("bin"),
            mk("fence"),
            mk("scratch"),
        );
        // The committed repository the worktree children branch from.
        git(&source, &["init", "--quiet"]);
        std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
        // Three lines, a literal tab, no trailing newline.
        std::fs::write(source.join("crlf.txt"), "a\r\nb\r\n").unwrap();
        std::fs::write(source.join("bad.txt"), [b'a', 0xff, b'b']).unwrap();
        if options.big_files {
            std::fs::write(source.join("many-lines.txt"), "\n".repeat(1_000_001)).unwrap();
            std::fs::write(source.join("huge.txt"), "x".repeat((1 << 20) + 1)).unwrap();
        }
        std::fs::write(source.join("lines.txt"), "first\n2\tmiddle\nlast").unwrap();
        // The host's own review state lives under `.rustain/` and is never part of the tree.
        std::fs::write(source.join(".gitignore"), ".rustain/\n").unwrap();
        // A directory the alias witness retargets, and a committed link out of the checkout.
        std::fs::create_dir_all(source.join("sub")).unwrap();
        std::fs::write(source.join("sub/keep.txt"), "keep\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", source.join("evil.txt")).unwrap();
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "--quiet", "-m", "base"]);
        // The registered executable lives in a directory only its owner can change.
        let exe = bin.join("peer");
        std::fs::copy(fixture_peer(), &exe).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let registration = config.join("acp-agents.toml");
        std::fs::write(
            &registration,
            profiles
                .iter()
                .map(|p| p.toml(&exe))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        std::fs::set_permissions(&registration, std::fs::Permissions::from_mode(0o600)).unwrap();

        let storage_dir = runner_dir.join("storage");
        std::fs::create_dir_all(&storage_dir).unwrap();
        let sessions_dir = mk("sessions");
        if options.record {
            // A persisted session leaves a footprint beside its store.
            std::fs::write(sessions_dir.join("conv-24-5.session.json"), b"{}").unwrap();
        }
        let storage = if options.record {
            Arc::new(FileSystemStorage::with_workspace_root(
                sessions_dir.clone(),
                source.clone(),
            )) as Arc<dyn StoragePort>
        } else {
            Arc::new(FileSystemStorage::new(storage_dir)) as Arc<dyn StoragePort>
        };
        let session = Arc::new(
            LandlockSandbox::new(abi, Vec::new(), std::slice::from_ref(&runner_dir))
                .expect("session Landlock sandbox"),
        ) as Arc<dyn SandboxManager>;
        let isolation = Arc::new(GitWorktreeIsolationProvider::with_sandbox(
            managed,
            session.clone(),
        ));
        let security = Arc::new(SecurityAdapter::new(source.clone())) as Arc<dyn SecurityPort>;
        security.set_mode(options.mode);
        let mode_source = security.clone();
        let noop_slot = Arc::new(arc_swap::ArcSwap::from_pointee(
            Arc::new(NoOpSandbox) as Arc<dyn SandboxManager>
        ));
        let factory_noop = noop_slot.clone();
        let parent_policy = Arc::new(tokio::sync::RwLock::new(SandboxPolicy::Permissive));
        let parent_tools = Arc::new(ToolSetAdapter::new(
            source.clone(),
            storage.clone(),
            noop_slot,
            parent_policy.clone(),
        )) as Arc<dyn ToolSetPort>;
        let approval = ApprovalRuntime::new_with_subagent_policy(
            1024,
            Arc::new(NoOpApprovalPersistence),
            options.policy,
        );
        let scheduler = ToolScheduler::new(
            security.clone(),
            parent_tools.clone(),
            approval.clone(),
            1024,
        );
        let (bus, events) = EventBus::new(1024);
        let bus = Arc::new(bus);
        let spool_dir = runner_dir.join("spool");
        let spool = Arc::new(SubagentSpool::new(spool_dir.clone()).await.unwrap());
        let review_dir = mk("review");
        let data_dir = mk("data");
        let journal = Arc::new(
            NodeJournal::open_workspace(&review_dir)
                .await
                .expect("journal"),
        );
        let admission = if options.durable {
            Some(
                rustain::infrastructure::subagent::authority_trust::admit_workspace_authority(
                    &review_dir,
                    &data_dir,
                    journal.clone(),
                    Arc::new(SystemClock::default()),
                )
                .await,
            )
        } else {
            None
        };
        let root = match options.root_budget {
            Some(budget) => {
                let mut base = CapabilityToken::r1_root(AgentId::root());
                base.budget = budget;
                CapabilityToken::root(
                    AgentId::root(),
                    base.capabilities,
                    budget,
                    3,
                    None,
                    Some(1_000),
                )
            }
            None => CapabilityToken::r1_root(AgentId::root()),
        };
        let root = admission.as_ref().map_or(root, |a| a.root.clone());
        let root_for_world = root.clone();
        let ledger = match &admission {
            Some(admission) => admission.ledger.clone(),
            None => Arc::new(AuthorityLedger::new(
                root.clone(),
                Arc::new(SystemClock::default()),
            )),
        };
        let authority = Arc::new(InProcessAuthorityProvider::new(ledger.clone()));
        let registry = Arc::new(NodeTree::new());

        let storage_for_record = storage.clone();
        let factory_session = session.clone();
        let factory_storage = storage.clone();
        let factory_network = options.network;
        let factory_plain = options.plain_tools;
        #[allow(clippy::type_complexity)]
        let tools_factory: Arc<
            dyn Fn(&Path) -> Result<Arc<dyn ToolSetPort>, SubagentError> + Send + Sync,
        > = Arc::new(move |workspace| {
            let path = std::fs::canonicalize(workspace)
                .map_err(|e| SubagentError::Internal(e.to_string()))?;
            let roots = vec![path.clone(), PathBuf::from("/dev/null")];
            let child = factory_session
                .for_child(&roots, Some(&path))
                .map_err(|e| SubagentError::Internal(e.to_string()))?;
            // An ordinary session whose own sandbox is off leaves the network open.
            let slot = if factory_plain {
                factory_noop.clone()
            } else {
                Arc::new(arc_swap::ArcSwap::from_pointee(child))
            };
            let policy = Arc::new(tokio::sync::RwLock::new(SandboxPolicy::WorkspaceWrite {
                writable_roots: roots,
                read_only_paths: Vec::new(),
                network: factory_network,
            }));
            let mut adapter = ToolSetAdapter::new(path, factory_storage.clone(), slot, policy);
            if !factory_plain {
                adapter.set_reap_descendants();
            }
            Ok(Arc::new(adapter) as Arc<dyn ToolSetPort>)
        });
        let agents = ExternalAgents::load(
            &config,
            &source,
            Vec::new(),
            scratch.clone(),
            Arc::new(arc_swap::ArcSwap::from_pointee(if options.enforcing {
                session.clone()
            } else {
                Arc::new(NoOpSandbox) as Arc<dyn SandboxManager>
            })),
        )
        .expect("registration present")
        .with_approval_wait(options.approval_wait);
        let agents_handle = agents.clone();
        let runner = Arc::new(
            InProcessSubagentRunner::new(
                Arc::new(LocalModel) as Arc<dyn StreamingProvider>,
                storage,
                security,
                parent_tools,
                approval.clone(),
                scheduler,
                bus.clone(),
                registry.clone(),
                parent_policy,
                spool,
                authority.clone(),
                root.clone(),
            )
            .with_isolation(source.clone(), isolation, tools_factory)
            .with_external_agents(agents),
        );
        // The review store lives beside, never inside, the source repository.
        let store = Arc::new(RecordingStore {
            inner: FileSystemArtifactStore::new(&review_dir),
            puts: parking_lot::Mutex::new(Vec::new()),
        });
        let merge_back = Arc::new(PatchMergeBack::new(
            source.clone(),
            store.clone(),
            journal.clone(),
            bus.clone(),
            Arc::new(GitPatchApplier::default()),
        ));
        let admitter = if options.record {
            let sandbox = rustain::domain::models::SandboxSession {
                scope: rustain::domain::models::SandboxScope {
                    writable_roots: vec![source.clone()],
                    network: false,
                    off: false,
                },
                status: rustain::domain::models::SandboxStatus::Enforced {
                    abi,
                    network_enforced: true,
                    unprotected: vec![],
                    missing_roots: vec![],
                    ipc_scoped: true,
                    broad_roots: vec![],
                    credentials_unprotected: false,
                    exposed_config: vec![],
                },
                adapter: "landlock".into(),
                configured_roots: vec![],
                provenance: Default::default(),
            };
            let scope = rustain::infrastructure::runtime::work_record::WorkScope::new(
                rustain::domain::models::work_record::Surface::Tui,
                Arc::new(sandbox),
                &source,
                &rustain::domain::models::AppConfig::default(),
            );
            storage_for_record.work_records().map(|port| {
                rustain::infrastructure::runtime::work_record::HostDispatchAdmitter::new(
                    port,
                    scope,
                    Arc::new(
                        || rustain::infrastructure::runtime::work_record::HostRoute {
                            provider: "host-provider".into(),
                            model: "host-model".into(),
                            tier: rustain::domain::models::work_record::Tier::Flagship,
                            mode: PermissionMode::Normal,
                        },
                    ),
                    bus.domain_tx.clone(),
                ) as Arc<dyn rustain::domain::ports::DispatchAdmitter>
            })
        } else {
            None
        };
        let executor = Arc::new(
            ForkJoinExecutor::new(
                runner.clone() as Arc<dyn SubagentRunner>,
                authority,
                ledger.clone(),
                bus.clone(),
                Arc::new(SystemClock::default()) as Arc<dyn Clock>,
                root,
            )
            .with_journal(journal)
            .with_artifact_store(store.clone(), HostBinding::new("host-w245", "w245"))
            .with_patch_merge_back(merge_back)
            .with_permission_source(mode_source)
            // The production policy: a user-originated patch is merged without review.
            .with_merge_back_policy(rustain::domain::services::patch_review::MergeBackPolicy {
                auto_approve_user_originated: true,
            })
            .with_dispatch_admitter(admitter),
        );
        Arc::new(Self {
            tmp: Arc::new(tmp),
            review_dir,
            data_dir,
            source,
            spool_dir,
            fence,
            sessions_dir,
            scratch,
            executor,
            runner,
            agents: agents_handle,
            root: root_for_world,
            store,
            registry,
            ledger,
            approval,
            bus,
            events: parking_lot::Mutex::new(events),
            notices: parking_lot::Mutex::new(Vec::new()),
        })
    }

    /// Enter the `/fanout` front door's spawn-and-publish core with a parsed operator command
    /// (plus `extra` local spokes) and return the cancel root and the completion handle.
    fn fanout(&self, command: &str, extra: Vec<SpokeSpec>) -> Wave {
        let spec = rustain::adapters::tui::fanout_spec::parse_fanout(Some(command))
            .expect("operator command parses");
        let mut request =
            rustain::adapters::tui::fanout_spec::to_request(&spec, "m").expect("request builds");
        request.concurrency += extra.len();
        request.spokes.extend(extra);
        request.session_id = Some("conv-24-5".into());
        self.run_request(request)
    }

    fn run_request(&self, request: ForkJoinRequest) -> Wave {
        let cancel = CancellationToken::new();
        rustain::infrastructure::runtime::wave_launch::spawn_wave_run(
            self.executor.clone() as Arc<dyn Orchestrator>,
            self.bus.clone(),
            "conv-24-5".to_string(),
            request,
            cancel.clone(),
            1,
        );
        Wave { cancel }
    }

    /// Drain the bus; the wave results once `WaveRunReady` arrived.
    fn drain(&self) -> Option<Vec<(AgentId, SpokeResult)>> {
        let mut events = self.events.lock();
        let mut ready = None;
        while let Ok(event) = events.try_recv() {
            match event {
                AppEvent::WaveRunReady(handle) => {
                    ready = Some(handle.snapshot().outcome.spokes);
                }
                AppEvent::SystemNotice { message, .. } => self.notices.lock().push(message),
                _ => {}
            }
        }
        ready
    }

    async fn results(&self) -> Vec<(AgentId, SpokeResult)> {
        let deadline = tokio::time::Instant::now() + LIMIT;
        loop {
            if let Some(results) = self.drain() {
                return results;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the wave must finish; notices: {:?}",
                self.notices.lock()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Every spoke's streamed output so far, by agent id.
    fn outputs(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let Ok(entries) = std::fs::read_dir(&self.spool_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("meta") {
                continue;
            }
            let Ok(meta) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta) else {
                continue;
            };
            let id = meta["agent_id"].as_str().unwrap_or_default().to_owned();
            let text = std::fs::read_to_string(path.with_extension("out")).unwrap_or_default();
            out.insert(id, text);
        }
        out
    }

    /// Wait (bounded, by state) until some spoke's output contains `needle`; its agent id.
    async fn wait_output(&self, needle: &str) -> String {
        let deadline = tokio::time::Instant::now() + LIMIT;
        loop {
            self.drain_notices_only();
            if let Some((id, _)) = self.outputs().into_iter().find(|(_, t)| t.contains(needle)) {
                return id;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no spoke streamed {needle:?}: {:?}; notices {:?}",
                self.outputs(),
                self.notices.lock()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn drain_notices_only(&self) {
        // `drain` consumes `WaveRunReady`; keep it for `results`.
    }

    /// Every captured change set held for review, as text.
    fn patches(&self) -> Vec<String> {
        self.store
            .puts
            .lock()
            .iter()
            .filter(|(artifact, _)| artifact.kind == ArtifactKind::Patch)
            .map(|(_, body)| String::from_utf8_lossy(body).into_owned())
            .collect()
    }

    /// An operator who answers each pending decision with `decide(tool, input)`; `None`
    /// leaves it pending. Every request it saw is kept.
    fn reviewer(
        self: &Arc<Self>,
        decide: impl Fn(&str, &serde_json::Value) -> Option<rustain::domain::models::ApprovalOutcome>
        + Send
        + 'static,
    ) -> Arc<parking_lot::Mutex<Vec<(String, serde_json::Value)>>> {
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut events = self.approval.subscribe();
        let approval = self.approval.clone();
        let log = seen.clone();
        tokio::spawn(async move {
            use rustain::domain::services::approval_runtime::ApprovalRuntimeEvent;
            while let Ok(event) = events.recv().await {
                if let ApprovalRuntimeEvent::Requested { id, tool, .. } = event {
                    let input = approval
                        .pending_review(
                            &id,
                            rustain::domain::services::approval_runtime::ReviewScope::AllTools,
                        )
                        .await
                        .map(|review| (*review.input).clone())
                        .unwrap_or(serde_json::Value::Null);
                    log.lock().push((tool.clone(), input.clone()));
                    if let Some(outcome) = decide(&tool, &input) {
                        approval
                            .resolve(&id, outcome, PermissionResolution::Operator)
                            .await;
                    }
                }
            }
        });
        seen
    }
}

struct Wave {
    cancel: CancellationToken,
}

fn external_spoke_count(results: &[(AgentId, SpokeResult)]) -> usize {
    results
        .iter()
        .filter(|(_, r)| matches!(r, SpokeResult::Completed { .. }))
        .count()
}

fn local_spoke() -> SpokeSpec {
    SpokeSpec {
        id: AgentId::new(),
        label: "LOCAL".into(),
        prompt: "say the local marker".into(),
        effective_model: "m".into(),
        tier: ModelTier::Flagship,
        tools_allow: ToolPolicy::InheritFromParent,
        waits_for: Vec::new(),
        role: SpokeRole::Leaf,
        agent_definition: None,
    }
}

// ─────────────────────────────── W1 · the team spoke ───────────────────────────────

/// AC1/W1: a mixed team — one local spoke and one spoke run by the pinned stdio process —
/// shows two differently labelled results on the real team bus, each under its own spoke.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn team_runs_a_pinned_stdio_spoke() {
    let Some(abi) = landlock("team_runs_a_pinned_stdio_spoke") else {
        return;
    };
    let world = World::start(abi, &[Profile::new("echo", &["echo"])], Options::default()).await;
    let _wave = world.fanout("acp echo 1 hello-from-the-operator", vec![local_spoke()]);
    let results = world.results().await;
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(
        external_spoke_count(&results),
        2,
        "{results:?} outputs={:?} notices={:?}",
        world.outputs(),
        world.notices.lock()
    );
    let outputs = world.outputs();
    assert!(
        outputs
            .values()
            .any(|t| t.contains("echo:hello-from-the-operator")),
        "the external peer's text reaches its own spoke: {outputs:?}"
    );
    let _ = &world.tmp;
}

fn failed(results: &[(AgentId, SpokeResult)]) -> usize {
    results
        .iter()
        .filter(|(_, r)| matches!(r, SpokeResult::Failed { .. }))
        .count()
}

fn cancelled(results: &[(AgentId, SpokeResult)]) -> usize {
    results
        .iter()
        .filter(|(_, r)| matches!(r, SpokeResult::Cancelled))
        .count()
}

fn with_fence(profile: &str, fence: &Path) -> Profile {
    let mut p = Profile::new(
        match profile {
            "hold" => "hold",
            _ => "other",
        },
        &[profile, &fence.to_string_lossy()],
    );
    p.read.push(fence.to_path_buf());
    p
}

/// AC1/W1: the peer streams an update and then waits; the operator sees that update under the
/// right spoke BEFORE the final reply is released, and only a successful end of turn completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_is_visible_before_the_final_reply_is_released() {
    let Some(abi) = landlock("an_update_is_visible_before_the_final_reply_is_released") else {
        return;
    };
    // The fence directory exists before the registration names it.
    let fence = tempfile::Builder::new()
        .prefix("acp245-fence-")
        .tempdir_in("/tmp")
        .unwrap();
    let fence_dir = std::fs::canonicalize(fence.path()).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&fence_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let world = World::start(abi, &[with_fence("hold", &fence_dir)], Options::default()).await;
    let _wave = world.fanout("acp hold 1 start", Vec::new());
    let spoke = world.wait_output("first-update").await;
    assert!(
        world.drain().is_none(),
        "the spoke must still be running while the update is already visible"
    );
    assert!(
        !world.outputs()[&spoke].contains("final-reply"),
        "the final reply is not released yet"
    );
    std::fs::write(fence_dir.join("release"), b"go").unwrap();
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    assert!(world.outputs()[&spoke].contains("final-reply"));
}

/// AC1/W1: a refusal, a token limit, a turn-request limit and a reported cancellation are each
/// visible as such even though the peer's reply was well-formed and it streamed text first;
/// none of them is a completed spoke. (`echo` is the end-of-turn positive control.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_success_stop_reasons_never_complete_the_spoke() {
    let Some(abi) = landlock("non_success_stop_reasons_never_complete_the_spoke") else {
        return;
    };
    let reasons = [
        ("refusal", "refused to continue"),
        ("max_tokens", "token limit"),
        ("max_turn_requests", "turn-request limit"),
        ("cancelled", "reported cancellation"),
    ];
    let profiles: Vec<Profile> = reasons
        .iter()
        .map(|(reason, _)| {
            Profile::new(
                match *reason {
                    "refusal" => "refusal",
                    "max_tokens" => "max-tokens",
                    "max_turn_requests" => "max-turn-requests",
                    _ => "cancelled",
                },
                &["stop", reason],
            )
        })
        .collect();
    let world = World::start(abi, &profiles, Options::default()).await;
    for ((reason, shown), profile) in reasons.iter().zip(&profiles) {
        let _ = reason;
        let _wave = world.fanout(&format!("acp {} 1 go", profile.name), Vec::new());
        let results = world.results().await;
        assert_eq!(
            external_spoke_count(&results),
            0,
            "{reason} must not complete: {results:?}"
        );
        let outputs = world.outputs();
        assert!(
            outputs.values().any(|t| t.contains(shown)),
            "{reason} is shown as such: {outputs:?}"
        );
        assert!(
            outputs.values().any(|t| t.contains("partial-update")),
            "the partial update is still shown before the status"
        );
    }
}

/// AC1/W1: an incompatible protocol version is refused before any prompt, and publishes no
/// success.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_incompatible_version_is_refused_before_a_prompt() {
    let Some(abi) = landlock("an_incompatible_version_is_refused_before_a_prompt") else {
        return;
    };
    let world = World::start(
        abi,
        &[Profile::new("v0", &["version", "0"])],
        Options::default(),
    )
    .await;
    let _wave = world.fanout("acp v0 1 never-sent", Vec::new());
    let results = world.results().await;
    assert_eq!(failed(&results), 1, "{results:?}");
    let outputs = world.outputs();
    assert!(
        outputs
            .values()
            .any(|t| t.contains("does not speak ACP version 1")),
        "{outputs:?}"
    );
    assert!(
        !outputs.values().any(|t| t.contains("echo:")),
        "the peer never received a prompt: {outputs:?}"
    );
}

/// AC1/W1 + the pre-SDK bound: a peer that sends an unfinished frame beyond the agreed limit
/// fails only its own spoke within the teardown bound; the sibling in the same wave still
/// delivers its update and completes. The bound is on admitted bytes: nothing near the
/// oversized frame was ever buffered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_unfinished_frame_fails_only_the_offending_spoke() {
    let Some(abi) = landlock("an_oversized_unfinished_frame_fails_only_the_offending_spoke") else {
        return;
    };
    let fence = tempfile::Builder::new()
        .prefix("acp245-fence-")
        .tempdir_in("/tmp")
        .unwrap();
    let fence_dir = std::fs::canonicalize(fence.path()).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&fence_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let world = World::start(
        abi,
        &[
            with_fence("hold", &fence_dir),
            Profile::new("oversize", &["oversize"]),
        ],
        Options::default(),
    )
    .await;
    // Two groups of the operator's grammar in one wave: build the request by hand from two
    // parsed halves.
    let mut request = to_request("acp hold 1 sibling");
    let offender = to_request("acp oversize 1 offender");
    request.concurrency += offender.concurrency;
    request.spokes.extend(offender.spokes);
    request.session_id = Some("conv-24-5".into());
    let _wave = world.run_request(request);
    let sibling = world.wait_output("first-update").await;
    let results_started = std::time::Instant::now();
    // The offender is failed by the boundary while the sibling is still live.
    let deadline = tokio::time::Instant::now() + LIMIT;
    let record = loop {
        if let Some(record) = world
            .agents
            .attempt_records()
            .into_iter()
            .find(|r| r.agent_id != sibling)
        {
            break record;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "offender never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        matches!(
            record.end,
            rustain::adapters::acp_client::driver::AttemptEnd::Failed(
                rustain::adapters::acp_client::driver::FailureKind::Violation(
                    rustain::adapters::acp_client::ingress::Violation::FrameTooLarge
                )
            )
        ),
        "{record:?}"
    );
    assert!(
        record.ingress.frame_high_water <= 1 << 20,
        "storage stayed within the frame limit: {:?}",
        record.ingress
    );
    assert!(
        results_started.elapsed() < Duration::from_secs(20),
        "finite teardown"
    );
    assert!(
        world.drain().is_none(),
        "the sibling is still running after the offender ended"
    );
    std::fs::write(fence_dir.join("release"), b"go").unwrap();
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    assert_eq!(failed(&results), 1, "{results:?}");
    assert!(world.outputs()[&sibling].contains("final-reply"));
}

fn to_request(command: &str) -> ForkJoinRequest {
    let spec = rustain::adapters::tui::fanout_spec::parse_fanout(Some(command)).unwrap();
    rustain::adapters::tui::fanout_spec::to_request(&spec, "m").unwrap()
}

fn wait_record(world: &World, not: Option<&str>) -> rustain::adapters::acp_client::AttemptRecord {
    let deadline = std::time::Instant::now() + LIMIT;
    loop {
        if let Some(record) = world
            .agents
            .attempt_records()
            .into_iter()
            .find(|r| Some(r.agent_id.as_str()) != not)
        {
            return record;
        }
        assert!(std::time::Instant::now() < deadline, "no attempt ended");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn is_violation(
    end: rustain::adapters::acp_client::driver::AttemptEnd,
    which: rustain::adapters::acp_client::ingress::Violation,
) -> bool {
    use rustain::adapters::acp_client::driver::{AttemptEnd, FailureKind};
    end == AttemptEnd::Failed(FailureKind::Violation(which))
}

/// W1 (callback bound): a peer with sixteen unanswered requests is served; a seventeenth
/// fails only that spoke, with its pending decisions settled as cancelled; the sibling lives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seventeenth_unanswered_callback_fails_only_the_offending_spoke() {
    let Some(abi) = landlock("a_seventeenth_unanswered_callback_fails_only_the_offending_spoke")
    else {
        return;
    };
    let fence = tempfile::Builder::new()
        .prefix("acp245-fence-")
        .tempdir_in("/tmp")
        .unwrap();
    let fence_dir = std::fs::canonicalize(fence.path()).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&fence_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut flood16 = Profile::new("flood16", &["flood", "16"]);
    flood16.fs_write = true;
    let mut flood17 = Profile::new("flood17", &["flood", "17"]);
    flood17.fs_write = true;
    let world = World::start(
        abi,
        &[with_fence("hold", &fence_dir), flood16, flood17],
        // No reviewer answers: every decision stays pending until the attempt ends.
        Options {
            policy: AutoApprovePolicy::Ask,
            approval_wait: Duration::from_secs(10),
            ..Options::default()
        },
    )
    .await;
    // Control: sixteen is within the bound (the spoke is then cancelled by the operator).
    let control = world.run_request(to_request("acp flood16 1 sixteen"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let pending = world
            .approval
            .pending_tool_requests(
                rustain::domain::services::approval_runtime::ReviewScope::AllTools,
            )
            .await;
        if pending.len() == 16 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "16 pending expected, got {} outputs={:?} records={:?} notices={:?}",
            pending.len(),
            world.outputs(),
            world.agents.attempt_records(),
            world.notices.lock()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        world.agents.attempt_records().is_empty(),
        "sixteen is still within the bound"
    );
    control.cancel.cancel();
    let results = world.results().await;
    assert_eq!(cancelled(&results), 1, "{results:?}");
    let record = wait_record(&world, None);
    let control_id = record.agent_id.clone();
    assert_eq!(record.ingress.callbacks_high_water, 16);
    assert!(
        world
            .approval
            .pending_tool_requests(
                rustain::domain::services::approval_runtime::ReviewScope::AllTools,
            )
            .await
            .is_empty(),
        "cancelling settled every pending decision"
    );

    // The seventeenth, beside a live sibling.
    let mut request = to_request("acp hold 1 sibling");
    let offender = to_request("acp flood17 1 offender");
    request.concurrency += offender.concurrency;
    request.spokes.extend(offender.spokes);
    request.session_id = Some("conv-24-5".into());
    let _wave = world.run_request(request);
    let sibling = world.wait_output("first-update").await;
    let deadline = std::time::Instant::now() + LIMIT;
    let record = loop {
        if let Some(record) = world
            .agents
            .attempt_records()
            .into_iter()
            .find(|r| r.agent_id != sibling && r.agent_id != control_id)
        {
            break record;
        }
        assert!(std::time::Instant::now() < deadline, "offender never ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        is_violation(
            record.end,
            rustain::adapters::acp_client::ingress::Violation::TooManyCallbacks
        ),
        "{record:?}"
    );
    assert_eq!(record.ingress.callbacks_high_water, 16, "{record:?}");
    assert!(world.drain().is_none(), "the sibling is still running");
    std::fs::write(fence_dir.join("release"), b"go").unwrap();
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    assert_eq!(failed(&results), 1, "{results:?}");
}

/// The notice text of a wave the executor refused as a whole.
async fn wave_refusal(world: &World) -> String {
    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        world.drain();
        if let Some(notice) = world
            .notices
            .lock()
            .iter()
            .find(|n| n.contains("Fan-out failed"))
        {
            return notice.clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "no refusal notice");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn assert_conserved(world: &World) {
    let snapshot = world
        .ledger
        .conservation(&world.root.id)
        .expect("root known");
    assert_eq!(
        snapshot.live_reservations,
        Budget::ZERO,
        "no reservation is left outstanding: {snapshot:?}"
    );
    assert_eq!(
        snapshot.available.requests + snapshot.consumed.requests,
        snapshot.total.requests,
        "{snapshot:?}"
    );
    assert_eq!(
        snapshot.available.cost_micros + snapshot.consumed.cost_micros,
        snapshot.total.cost_micros,
        "{snapshot:?}"
    );
}

/// AC2/W2: the child allowance and slot are reserved under the live parent before the first
/// child instruction. With room for exactly one child, two concurrent contenders cannot both
/// start: one process exists, the other spoke is refused with nothing started, and the ledger
/// is conserved once both are over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_fitting_reserved_spoke_execs() {
    let Some(abi) = landlock("only_a_fitting_reserved_spoke_execs") else {
        return;
    };
    let fence = tempfile::Builder::new()
        .prefix("acp245-fence-")
        .tempdir_in("/tmp")
        .unwrap();
    let fence_dir = std::fs::canonicalize(fence.path()).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&fence_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Positive control: funded for both spokes, both start.
    let world = World::start(
        abi,
        &[with_fence("hold", &fence_dir)],
        Options {
            root_budget: Some(funded_for(2, 2)),
            ..Options::default()
        },
    )
    .await;
    std::fs::write(fence_dir.join("release"), b"go").unwrap();
    let _wave = world.fanout("acp hold 2 both", Vec::new());
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 2, "{results:?}");
    assert_eq!(world.agents.started_count(), 2);
    assert_conserved(&world);
    std::fs::remove_file(fence_dir.join("release")).unwrap();

    // The last fitting reservation: room for one child only.
    let world = World::start(
        abi,
        &[with_fence("hold", &fence_dir)],
        Options {
            root_budget: Some(funded_for(2, 1)),
            ..Options::default()
        },
    )
    .await;
    let _wave = world.fanout("acp hold 2 contend", Vec::new());
    let winner = world.wait_output("first-update").await;
    // Give the loser every chance to (wrongly) start.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        world.agents.started_count(),
        1,
        "the contenders cannot both start"
    );
    std::fs::write(fence_dir.join("release"), b"go").unwrap();
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    assert_eq!(failed(&results), 1, "{results:?}");
    assert!(world.outputs()[&winner].contains("final-reply"));
    assert_eq!(world.agents.started_count(), 1);
    assert_conserved(&world);
}

/// AC2/W2: every refusal happens before exec and no process ever exists: an unregistered
/// profile, a profile that names a credential (a paid route no host cap can bound), an
/// absent allowance, and no enforcing sandbox, the last even in YOLO.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_refusal_is_before_exec() {
    let Some(abi) = landlock("every_refusal_is_before_exec") else {
        return;
    };
    let mut paid = Profile::new("paid", &["echo"]);
    paid.env = vec![("OPENAI_API_KEY", "sk-not-a-real-key")];
    let echo = Profile::new("echo", &["echo"]);

    // Unregistered and paid profiles (a sound sandbox, a sound grant).
    let world = World::start(abi, &[echo.clone(), paid], Options::default()).await;
    for command in ["acp nosuch 1 x", "acp paid 1 x"] {
        let _wave = world.fanout(command, Vec::new());
        let results = world.results().await;
        assert_eq!(failed(&results), 1, "{command}: {results:?}");
    }
    assert_eq!(world.agents.started_count(), 0);

    // No enforcing sandbox, in YOLO: refused, never run unconfined.
    let world = World::start(
        abi,
        std::slice::from_ref(&echo),
        Options {
            enforcing: false,
            mode: PermissionMode::Yolo,
            ..Options::default()
        },
    )
    .await;
    let _wave = world.fanout("acp echo 1 x", Vec::new());
    let results = world.results().await;
    assert_eq!(failed(&results), 1, "{results:?}");
    assert_eq!(world.agents.started_count(), 0);

    // An absent allowance: the coordinator can fund the wave but not one child.
    let world = World::start(
        abi,
        std::slice::from_ref(&echo),
        Options {
            root_budget: Some(funded_for(1, 0)),
            ..Options::default()
        },
    )
    .await;
    let _wave = world.fanout("acp echo 1 x", Vec::new());
    let results = world.results().await;
    assert_eq!(failed(&results), 1, "{results:?}");
    assert_eq!(world.agents.started_count(), 0);
    assert_conserved(&world);

    // A revoked grant: the wave is refused as a whole.
    let world = World::start(abi, std::slice::from_ref(&echo), Options::default()).await;
    world
        .ledger
        .revoke(&world.root.id)
        .expect("revoke the coordinator grant");
    let _wave = world.fanout("acp echo 1 x", Vec::new());
    let notice = wave_refusal(&world).await;
    assert!(!notice.is_empty());
    assert_eq!(world.agents.started_count(), 0);
}

/// AC3/W3: the peer and its descendant see exactly the operator's profile: the one listed
/// environment marker and private scratch; an unlisted variable, the spoke's own brokered
/// workspace file, a protected file, a sibling's file and a handle the host leaked into the
/// process are all unavailable, and no socket of any family can be created.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_and_descendant_receive_only_their_profile() {
    let Some(abi) = landlock("peer_and_descendant_receive_only_their_profile") else {
        return;
    };
    let base = tempfile::Builder::new()
        .prefix("acp245-probe-")
        .tempdir_in("/tmp")
        .unwrap();
    let base_dir = std::fs::canonicalize(base.path()).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&base_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let shared = base_dir.join("shared.txt");
    let protected = base_dir.join("protected.txt");
    let sibling = base_dir.join("sibling.txt");
    for (path, text) in [
        (&shared, "shared"),
        (&protected, "secret"),
        (&sibling, "sibling"),
    ] {
        std::fs::write(path, text).unwrap();
    }
    // A host handle that leaks into any child that does not close it: no O_CLOEXEC.
    let leaked = std::ffi::CString::new(protected.to_string_lossy().as_bytes()).unwrap();
    let leaked_fd = unsafe { libc::open(leaked.as_ptr(), libc::O_RDONLY) };
    assert!(leaked_fd >= 3);
    let mut probe = Profile::new(
        "probe",
        &[
            "probe",
            &shared.to_string_lossy(),
            &protected.to_string_lossy(),
            &sibling.to_string_lossy(),
        ],
    );
    probe.env = vec![("MARKER", "harmless")];
    probe.read = vec![shared.clone()];
    let world = World::start(abi, &[probe], Options::default()).await;
    let _wave = world.fanout("acp probe 1 go", Vec::new());
    let results = world.results().await;
    unsafe { libc::close(leaked_fd) };
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    let report = world
        .outputs()
        .into_values()
        .find(|t| t.contains("PROBE"))
        .expect("the peer reported");
    let (own, descendant) = report.split_once(";child[").expect("a descendant reported");
    // Positive controls: what the profile lists is there.
    assert!(own.contains("env=[\"MARKER\"]"), "{report}");
    assert!(own.contains("scratch_write=true"), "{report}");
    assert!(
        own.contains(&format!("{}:readable/denied", shared.display())),
        "the listed read grant is readable and not writable: {report}"
    );
    assert!(descendant.contains("scratch_write=true"), "{report}");
    assert!(descendant.contains("env=[\"MARKER\"]"), "{report}");
    for scope in [own, descendant] {
        for path in [&protected, &sibling] {
            assert!(
                scope.contains(&format!("{}:denied", path.display())),
                "{} must be unavailable: {report}",
                path.display()
            );
        }
        assert!(scope.contains("socket=denied"), "{report}");
        assert!(
            scope.contains("fds=[]"),
            "no inherited host handle: {report}"
        );
    }
    assert!(own.contains("unix=denied"), "{report}");
    assert!(
        own.contains("seed.txt:denied/denied") && own.contains("workspace_create=false"),
        "the spoke's own brokered workspace is not reachable by the process: {report}"
    );
    // The spoke's real workspace file is untouched.
    assert!(!world.source.join("direct-write.txt").exists());
}

fn script_profile(name: &'static str, ops: &[&str]) -> Profile {
    let mut args = vec!["script"];
    args.extend_from_slice(ops);
    let mut p = Profile::new(name, &args);
    p.fs_read = true;
    p.fs_write = true;
    p.terminal = true;
    p
}

fn once() -> Option<rustain::domain::models::ApprovalOutcome> {
    Some(rustain::domain::models::ApprovalOutcome::Once)
}

fn reject() -> Option<rustain::domain::models::ApprovalOutcome> {
    Some(rustain::domain::models::ApprovalOutcome::Reject { feedback: None })
}

/// The `opN=` results of the only external spoke, in order.
fn ops_of(world: &World) -> Vec<String> {
    let text = world
        .outputs()
        .into_values()
        .find(|t| t.contains("op0="))
        .unwrap_or_default();
    text.split('\u{1e}')
        .filter(|chunk| !chunk.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The output of the spokes that appeared after `seen`.
fn fresh_outputs(world: &World, seen: &std::collections::BTreeSet<String>) -> String {
    world
        .outputs()
        .into_iter()
        .filter(|(id, _)| !seen.contains(id))
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("|")
}

// ─────────────────────────────── W5 · files through the broker ───────────────────────────────

/// AC5/W5: a middle line selected by one-based line number and count comes back as exactly
/// `2<TAB>middle` (no display prefix, no extra line); an authorized write is read back byte for
/// byte and the very same bytes are in the change set held for review.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stdio_file_requests_return_and_change_exactly_the_authorized_bytes() {
    let Some(abi) = landlock("stdio_file_requests_return_and_change_exactly_the_authorized_bytes")
    else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile(
            "files",
            &[
                "read:@cwd/lines.txt:2:1",
                "read:@cwd/lines.txt",
                "write:@cwd/out.txt:exact-bytes-24-5",
                "read:@cwd/out.txt",
                "read:@cwd/crlf.txt",
                "read:@cwd/bad.txt",
            ],
        )],
        Options::default(),
    )
    .await;
    let _wave = world.fanout("acp files 1 go", Vec::new());
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    let ops = ops_of(&world);
    assert_eq!(ops[0], "op0=ok:[2\tmiddle]", "{ops:?}");
    assert_eq!(ops[1], "op1=ok:[first\n2\tmiddle\nlast]", "{ops:?}");
    assert_eq!(ops[2], "op2=ok", "{ops:?}");
    assert_eq!(ops[3], "op3=ok:[exact-bytes-24-5]", "{ops:?}");
    // CRLF endings and the final newline are the file's own bytes (a read-and-write-back
    // changes nothing).
    assert_eq!(ops[4], "op4=ok:[a\r\nb\r\n]", "{ops:?}");
    // Undecodable bytes are refused, not replaced (a write-back would change the file).
    assert!(ops[5].starts_with("op5=err:"), "{ops:?}");
    let patches = world.patches();
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert!(
        patches[0].contains("out.txt") && patches[0].contains("+exact-bytes-24-5"),
        "{patches:?}"
    );
}

/// AC5/W5: a read-only grant refuses writes (and a write-only grant refuses reads) as unadvertised
/// methods; a denied review changes nothing and discloses nothing; a path outside the spoke's
/// workspace, a symlink out of it and another session's id are refused with no content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_file_requests_change_and_disclose_nothing() {
    let Some(abi) = landlock("refused_file_requests_change_and_disclose_nothing") else {
        return;
    };
    let outside = tempfile::Builder::new()
        .prefix("acp245-outside-")
        .tempdir_in("/tmp")
        .unwrap();
    let secret = std::fs::canonicalize(outside.path())
        .unwrap()
        .join("secret.txt");
    std::fs::write(&secret, "TOP-SECRET-CONTENT").unwrap();
    let secret_text = secret.to_string_lossy().into_owned();
    let mut read_only = script_profile(
        "readonly",
        &["write:@cwd/seed.txt:overwritten", "read:@cwd/seed.txt"],
    );
    read_only.fs_write = false;
    let denied = script_profile(
        "denied",
        &[
            "write:@cwd/seed.txt:never",
            "read:@cwd/lines.txt",
            "readx:@cwd/seed.txt",
        ],
    );
    let escape = script_profile(
        "escape",
        &[
            &format!("read:{secret_text}"),
            "read:@cwd/../../escape.txt",
            "read:/etc/hostname",
        ],
    );
    let world = World::start(
        abi,
        &[read_only, denied, escape],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    // The operator allows reads and refuses every write and command.
    let _reviewer = world.reviewer(|tool, _| match tool {
        "Read" => once(),
        _ => reject(),
    });
    let _wave = world.fanout("acp readonly 1 go", Vec::new());
    let _ = world.results().await;
    let ops = ops_of(&world);
    assert_eq!(
        ops[0], "op0=err:Method not found",
        "an unadvertised write: {ops:?}"
    );
    assert_eq!(ops[1], "op1=ok:[seed\n]", "reads stay independent: {ops:?}");
    assert!(world.patches().is_empty(), "nothing was written");

    let seen: std::collections::BTreeSet<String> = world.outputs().into_keys().collect();
    let _wave = world.fanout("acp denied 1 go", Vec::new());
    let _ = world.results().await;
    let all = fresh_outputs(&world, &seen);
    assert!(all.contains("op0=err:"), "a denied write fails: {all}");
    assert!(
        !all.contains("overwritten") && !all.contains("never"),
        "{all}"
    );
    assert!(world.patches().is_empty(), "a denied write changed nothing");

    let seen: std::collections::BTreeSet<String> = world.outputs().into_keys().collect();
    let _wave = world.fanout("acp escape 1 go", Vec::new());
    let _ = world.results().await;
    let all = fresh_outputs(&world, &seen);
    assert!(
        !all.contains("TOP-SECRET-CONTENT"),
        "no content leaked: {all}"
    );
    assert!(
        !all.contains("op0=ok") && !all.contains("op1=ok") && !all.contains("op2=ok"),
        "{all}"
    );
    // A real file outside the workspace is still intact and nothing in the review store
    // mentions it.
    assert_eq!(
        std::fs::read_to_string(&secret).unwrap(),
        "TOP-SECRET-CONTENT"
    );
}

// ─────────────────────────────── W4 · permission ───────────────────────────────

/// AC4/W4: a presented operation is mapped conservatively and decided by the local approval
/// runtime. An approval returns only the one-use option (never the always option); a denial
/// returns the rejecting one; an operation that cannot be verified, names a path outside the
/// workspace, needs a capability the profile did not grant or is a fetch is refused without
/// ever reaching the operator.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permission_is_mapped_and_decided_locally_and_never_persistent() {
    let Some(abi) = landlock("permission_is_mapped_and_decided_locally_and_never_persistent")
    else {
        return;
    };
    let mut ops = vec![
        "perm:edit:@cwd/seed.txt".to_owned(),
        "perm:edit:@cwd/lines.txt".to_owned(),
        "perm:read:@cwd/seed.txt".to_owned(),
        "perm:execute:echo hi".to_owned(),
        "perm:other:".to_owned(),
        "perm:fetch:".to_owned(),
        "perm:edit:/etc/hostname".to_owned(),
    ];
    let refs: Vec<&str> = ops.iter().map(String::as_str).collect();
    let mut profile = script_profile("perm", &refs);
    profile.terminal = false;
    ops.clear();
    let world = World::start(
        abi,
        &[profile],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    // Allow the first edit, refuse the second, allow reads; nothing else may arrive.
    let seen = world.reviewer(|tool, input| match (tool, input["file_path"].as_str()) {
        ("Write", Some(path)) if path.ends_with("seed.txt") => once(),
        ("Read", _) => once(),
        _ => reject(),
    });
    let _wave = world.fanout("acp perm 1 go", Vec::new());
    let _ = world.results().await;
    let ops = ops_of(&world);
    assert_eq!(
        ops[0], "op0=selected:allow",
        "one-use option, not allow-always: {ops:?}"
    );
    assert_eq!(
        ops[1], "op1=selected:reject",
        "local policy denies the same kind of op: {ops:?}"
    );
    assert_eq!(ops[2], "op2=selected:allow", "{ops:?}");
    assert_eq!(
        ops[3], "op3=selected:reject",
        "an ungranted capability: {ops:?}"
    );
    assert_eq!(
        ops[4], "op4=selected:reject",
        "an unverifiable action: {ops:?}"
    );
    assert_eq!(
        ops[5], "op5=selected:reject",
        "a fetch has no local route: {ops:?}"
    );
    assert_eq!(
        ops[6], "op6=selected:reject",
        "outside the workspace: {ops:?}"
    );
    let tools: Vec<String> = seen.lock().iter().map(|(tool, _)| tool.clone()).collect();
    assert_eq!(
        tools,
        ["Write", "Write", "Read"],
        "only verifiable operations reach the operator"
    );
    assert!(
        world.patches().is_empty(),
        "a permission answer changes nothing by itself"
    );
}

/// AC4/W4: no approval route (or a late one) never grants: with nobody to ask, the decision
/// times out as cancelled; when the operator cancels the spoke while a decision is pending, the
/// peer receives the cancelled outcome and the old reply, delivered later, finds no record,
/// while a decision pending for another attempt is untouched by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_decision_and_its_stale_reply_grant_nothing() {
    let Some(abi) = landlock("a_cancelled_decision_and_its_stale_reply_grant_nothing") else {
        return;
    };
    let ask = script_profile("ask", &["perm:edit:@cwd/seed.txt", "say:after"]);
    let world = World::start(
        abi,
        &[ask],
        Options {
            policy: AutoApprovePolicy::Ask,
            approval_wait: Duration::from_secs(120),
            ..Options::default()
        },
    )
    .await;
    // Two attempts, each with one pending decision and no reviewer.
    let wave = world.fanout("acp ask 2 go", Vec::new());
    let deadline = tokio::time::Instant::now() + LIMIT;
    let pending = loop {
        let pending = world
            .approval
            .pending_tool_requests(
                rustain::domain::services::approval_runtime::ReviewScope::AllTools,
            )
            .await;
        if pending.len() == 2 {
            break pending;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "two decisions pending"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let (first, second) = (pending[0].clone(), pending[1].clone());
    // The whole wave is cancelled by the operator: both decisions are settled as cancelled.
    wave.cancel.cancel();
    let results = world.results().await;
    assert_eq!(cancelled(&results), 2, "{results:?}");
    // The old replies, delivered after the attempts ended, find nothing to grant.
    for stale in [first, second] {
        assert!(
            !world
                .approval
                .resolve(
                    &stale.id,
                    rustain::domain::models::ApprovalOutcome::Once,
                    PermissionResolution::Operator,
                )
                .await,
            "a stale reply must find no pending record"
        );
    }
    assert!(world.patches().is_empty());

    // Nobody to ask and a short wait: the decision is cancelled, never granted.
    let world = World::start(
        abi,
        &[script_profile(
            "ask",
            &["perm:edit:@cwd/seed.txt", "say:after"],
        )],
        Options {
            policy: AutoApprovePolicy::Ask,
            approval_wait: Duration::from_millis(300),
            ..Options::default()
        },
    )
    .await;
    let _wave = world.fanout("acp ask 1 go", Vec::new());
    let _ = world.results().await;
    assert_eq!(ops_of(&world)[0], "op0=cancelled");
}

// ─────────────────────────────── W6 · terminals ───────────────────────────────

/// AC6/W6: an approved command runs under the local pipeline; its output is recognizable and
/// bounded, its exit status is reported, kill and release end a long-running command, a released
/// handle does nothing, and an effect shows up in the change set only when approved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_lifecycle_runs_under_the_local_pipeline_and_is_bounded() {
    let Some(abi) = landlock("terminal_lifecycle_runs_under_the_local_pipeline_and_is_bounded")
    else {
        return;
    };
    let world = World::start(
        abi,
        &[
            script_profile(
                "term",
                &[
                    "term:echo TERMINAL-MARKER-24-5; touch approved-marker.txt",
                    "termwait",
                    "termout",
                    "term:yes abcdefghij | head -c 400",
                    "termwait",
                    "termout",
                    "term:sleep 60",
                    "termkill",
                    "termwait",
                    "term:sleep 60",
                    "termrelease",
                    "termout",
                ],
            ),
            script_profile("denied", &["term:touch denied-marker.txt", "say:done"]),
        ],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    let _reviewer = world.reviewer(|tool, input| {
        let command = input["command"].as_str().unwrap_or_default();
        match tool {
            "Bash" if command.contains("denied-marker") => reject(),
            "Bash" => once(),
            _ => reject(),
        }
    });
    let _wave = world.fanout("acp term 1 go", Vec::new());
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    let ops = ops_of(&world);
    assert!(ops[0].starts_with("op0=ok:term-"), "{ops:?}");
    assert_eq!(ops[1], "op1=ok:exit=Some(0)/None", "{ops:?}");
    assert!(
        ops[2].contains("TERMINAL-MARKER-24-5") && ops[2].contains("Some(Some(0))"),
        "{ops:?}"
    );
    assert!(ops[4].starts_with("op4=ok:exit=Some(0)"), "{ops:?}");
    // The retained output is bounded by the byte limit the peer asked for (64).
    let bounded = ops[5]
        .split_once("[")
        .and_then(|(_, rest)| rest.split_once("]truncated="))
        .expect("output shape");
    assert!(
        bounded.0.len() <= 64 && bounded.1.starts_with("true"),
        "{ops:?}"
    );
    assert!(ops[7].starts_with("op7=ok"), "kill: {ops:?}");
    assert!(
        ops[8].starts_with("op8=ok:exit=None/Some"),
        "killed, not exited: {ops:?}"
    );
    assert!(ops[10].starts_with("op10=ok"), "release: {ops:?}");
    assert!(
        ops[11].starts_with("op11=err:"),
        "a released handle does nothing: {ops:?}"
    );
    let patches = world.patches();
    assert!(
        patches.iter().any(|p| p.contains("approved-marker.txt")),
        "the approved command's effect is in the change set: {patches:?}"
    );

    // A denied command leaves no marker.
    let _wave = world.fanout("acp denied 1 go", Vec::new());
    let denied_results = world.results().await;
    assert!(
        !world
            .patches()
            .iter()
            .any(|p| p.contains("denied-marker.txt")),
        "a denied command has no effect"
    );
    let all = world.outputs().into_values().collect::<Vec<_>>().join("|");
    assert!(
        all.contains("op0=err:"),
        "{all} / {denied_results:?} / {:?}",
        world.agents.attempt_records()
    );
}

/// AC6/W6: a handle belongs to the attempt that created it: a concurrent sibling that learned
/// the id can neither read the terminal's output nor kill its process, which keeps running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_handle_belongs_to_one_spoke() {
    let Some(abi) = landlock("a_terminal_handle_belongs_to_one_spoke") else {
        return;
    };
    use std::os::unix::fs::PermissionsExt as _;
    let mk = |prefix: &str| {
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, path)
    };
    let (_a_keep, a_dir) = mk("acp245-a-");
    let (_b_keep, b_dir) = mk("acp245-b-");
    let tid = b_dir.join("tid");
    let mut owner = script_profile(
        "owner",
        &[
            "term:sleep 120",
            &format!("fence:{}", a_dir.display()),
            "termout",
        ],
    );
    owner.read = vec![a_dir.clone()];
    let mut thief = script_profile(
        "thief",
        &[
            &format!("fence:{}", b_dir.display()),
            &format!("termout-of:{}", tid.display()),
            &format!("termkill-of:{}", tid.display()),
        ],
    );
    thief.read = vec![b_dir.clone()];
    let world = World::start(abi, &[owner, thief], Options::default()).await;
    let mut request = to_request("acp owner 1 own");
    let other = to_request("acp thief 1 steal");
    request.concurrency += other.concurrency;
    request.spokes.extend(other.spokes);
    request.session_id = Some("conv-24-5".into());
    let _wave = world.run_request(request);
    // The sandboxed owner can write nowhere but its scratch: the host relays its handle id
    // (the way a sibling that learned it would have).
    let owner_id = world.wait_output("op0=ok:term-").await;
    let text = world.outputs()[&owner_id].clone();
    let handle = text
        .split("op0=ok:")
        .nth(1)
        .and_then(|rest| rest.split('\u{1e}').next())
        .expect("owner handle")
        .to_owned();
    std::fs::write(&tid, handle).unwrap();
    std::fs::write(b_dir.join("release"), b"go").unwrap();
    // The thief's attempts finish (as failures of individual requests, not of the spoke).
    let thief_id = world.wait_output("op1=").await;
    let deadline = tokio::time::Instant::now() + LIMIT;
    while !world.outputs()[&thief_id].contains("op2=") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "thief never finished"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stolen = world.outputs()[&thief_id].clone();
    assert!(
        stolen.contains("op1=err:") && stolen.contains("op2=err:"),
        "{stolen}"
    );
    // The owner's process is still alive: its output reports no exit status.
    std::fs::write(a_dir.join("release"), b"go").unwrap();
    let deadline = tokio::time::Instant::now() + LIMIT;
    while !world.outputs()[&owner_id].contains("op2=") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "owner never finished"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        world.outputs()[&owner_id].contains("exit=None"),
        "the owner's command was not killed by the sibling: {:?}",
        world.outputs()[&owner_id]
    );
}

// ─────────────────────────────── W7 · finishing once under failure ───────────────────────────────

fn pid_gone(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        // A zombie awaiting its (container) init is no longer a running process.
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z')),
    }
}

fn pids_in(text: &str) -> Vec<i32> {
    text.split("pid=")
        .skip(1)
        .filter_map(|rest| {
            rest.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .ok()
        })
        .collect()
}

fn fence_dir(prefix: &str) -> (tempfile::TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap();
    let path = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    (dir, path)
}

fn holder(name: &'static str, fence: &Path) -> Profile {
    let mut p = script_profile(
        name,
        &[
            "descendant",
            &format!("fence:{}", fence.display()),
            "say:alive",
        ],
    );
    p.read.push(fence.to_path_buf());
    p
}

/// AC7/W7: the operator's Kill of ONE spoke (the Agents view's confirmed `x`, the registry's
/// subtree kill) ends that attempt, its process group and its descendant, within the bound; its
/// sibling in the same wave stays live and then produces its result. Separate control: the
/// whole-wave cancel ends both. A peer that ignores cancellation is still reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_reaps_the_process_tree_and_settles_once() {
    let Some(abi) = landlock("cancel_reaps_the_process_tree_and_settles_once") else {
        return;
    };
    let (_keep, fence) = fence_dir("acp245-w7-");
    let world = World::start(abi, &[holder("hold2", &fence)], Options::default()).await;
    let _wave = world.fanout("acp hold2 2 two", Vec::new());
    // Both live, each with a descendant.
    let deadline = tokio::time::Instant::now() + LIMIT;
    let live = loop {
        let outs = world.outputs();
        let with_pid: Vec<(String, i32)> = outs
            .iter()
            .filter_map(|(id, t)| pids_in(t).first().map(|p| (id.clone(), *p)))
            .collect();
        if with_pid.len() == 2 {
            break with_pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "both spokes live: {outs:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let (victim, victim_pid) = live[0].clone();
    let (sibling, sibling_pid) = live[1].clone();
    assert!(!pid_gone(victim_pid) && !pid_gone(sibling_pid));
    // The selected-agent kill path (registry subtree kill), not the wave token.
    let victim_agent = world
        .registry
        .list()
        .await
        .into_iter()
        .map(|entry| entry.agent_id)
        .find(|id| id.as_str() == victim)
        .expect("victim registered");
    world
        .registry
        .cascade_kill(&victim_agent, Duration::from_secs(10))
        .await
        .expect("kill selected");
    let deadline = tokio::time::Instant::now() + LIMIT;
    while !pid_gone(victim_pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "victim descendant still alive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!pid_gone(sibling_pid), "the sibling's tree is untouched");
    assert!(
        world.drain().is_none(),
        "the wave is still running for the sibling"
    );
    std::fs::write(fence.join("release"), b"go").unwrap();
    let results = world.results().await;
    assert_eq!(cancelled(&results), 1, "{results:?}");
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    assert!(world.outputs()[&sibling].contains("alive"));
    assert!(world.outputs()[&victim].contains("was cancelled"));
    assert!(
        pid_gone(sibling_pid),
        "a completed spoke leaves no descendant"
    );
    assert_conserved(&world);
    std::fs::remove_file(fence.join("release")).unwrap();

    // Control: the whole-wave cancel ends both.
    let before = world.outputs().len();
    let wave = world.fanout("acp hold2 2 two", Vec::new());
    let deadline = tokio::time::Instant::now() + LIMIT;
    let pids = loop {
        let pids: Vec<i32> = world.outputs().values().flat_map(|t| pids_in(t)).collect();
        if world.outputs().len() >= before + 2 && pids.len() >= 4 {
            break pids;
        }
        assert!(tokio::time::Instant::now() < deadline, "second wave live");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    wave.cancel.cancel();
    let results = world.results().await;
    assert_eq!(cancelled(&results), 2, "{results:?}");
    let deadline = tokio::time::Instant::now() + LIMIT;
    while !pids.iter().all(|p| pid_gone(*p)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "descendants alive after wave cancel"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_conserved(&world);
}

/// AC7/W7: a disconnecting peer, a peer that ignores cancellation until its deadline, and a
/// finished peer with a descendant each end exactly once, with their descendants reaped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eof_and_deadline_end_once_and_reap() {
    let Some(abi) = landlock("eof_and_deadline_end_once_and_reap") else {
        return;
    };
    let mut slow = Profile::new("ignores", &["ignore-cancel"]);
    slow.runtime_secs = Some(1);
    slow.teardown_secs = Some(2);
    let world = World::start(
        abi,
        &[
            Profile::new("dies", &["exit-after-update"]),
            slow,
            script_profile("tree", &["descendant", "pid", "say:done"]),
        ],
        Options::default(),
    )
    .await;
    let _w = world.fanout("acp dies 1 x", Vec::new());
    let results = world.results().await;
    assert_eq!(
        failed(&results),
        1,
        "EOF is a failure, not a completion: {results:?}"
    );
    let _w = world.fanout("acp ignores 1 x", Vec::new());
    let results = world.results().await;
    assert_eq!(failed(&results), 1, "{results:?}");
    let _w = world.fanout("acp tree 1 x", Vec::new());
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    let pids: Vec<i32> = world.outputs().values().flat_map(|t| pids_in(t)).collect();
    assert!(!pids.is_empty());
    let deadline = tokio::time::Instant::now() + LIMIT;
    while !pids.iter().all(|p| pid_gone(*p)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "owned pid survived completion"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    use rustain::adapters::acp_client::driver::AttemptEnd;
    let ends: Vec<AttemptEnd> = world
        .agents
        .attempt_records()
        .iter()
        .map(|r| r.end)
        .collect();
    assert_eq!(ends.len(), 3, "each attempt ended exactly once: {ends:?}");
    assert!(ends.contains(&AttemptEnd::TimedOut) && ends.contains(&AttemptEnd::EndTurn));
    assert_conserved(&world);
}

// ─────────────────────────────── W8 · records under the real parent task ───────────────────────────────

fn read_records(world: &World) -> Vec<rustain::domain::models::work_record::Record> {
    let dir = world.sessions_dir.join("conv-24-5").join("work-record");
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|f| rustain::domain::models::work_record::read(&std::fs::read(f).unwrap()).unwrap())
        .collect()
}

fn script_with_fence(name: &'static str, fence: &Path) -> Profile {
    let mut p = script_profile(
        name,
        &["say:up", &format!("fence:{}", fence.display()), "say:done"],
    );
    p.read.push(fence.to_path_buf());
    p
}

/// AC8/W8: two overlapping governed dispatch groups under ONE live coordinator grant each open
/// their own parent task before their child launches; the second child settles first, then the
/// first; reopened, each parent holds exactly its own child's settlement, each child's `begin`
/// links to its own parent, and the parents share the coordinator's grant. Ungrouped `/fanout`
/// invents no parent: it writes no record at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bound_external_turns_use_the_task_recorder() {
    use rustain::domain::models::work_record::{Body, Surface};
    let Some(abi) = landlock("bound_external_turns_use_the_task_recorder") else {
        return;
    };
    let (_ka, fence_a) = fence_dir("acp245-ra-");
    let (_kb, fence_b) = fence_dir("acp245-rb-");
    let world = World::start(
        abi,
        &[
            script_with_fence("seta", &fence_a),
            script_with_fence("setb", &fence_b),
        ],
        Options {
            record: true,
            ..Options::default()
        },
    )
    .await;
    let mut request = to_request("acp seta 1 first");
    let second = to_request("acp setb 1 second");
    let (id_a, id_b) = (request.spokes[0].id.clone(), second.spokes[0].id.clone());
    request.concurrency += second.concurrency;
    request.spokes.extend(second.spokes);
    request.groups = vec![
        rustain::domain::ports::DispatchGroup {
            label: "A".into(),
            spokes: vec![id_a],
        },
        rustain::domain::ports::DispatchGroup {
            label: "B".into(),
            spokes: vec![id_b],
        },
    ];
    request.session_id = Some("conv-24-5".into());
    let _wave = world.run_request(request);
    // Both parents and both children have begun before either child settles.
    let deadline = tokio::time::Instant::now() + LIMIT;
    while world
        .outputs()
        .values()
        .filter(|t| t.contains("up"))
        .count()
        < 2
    {
        assert!(tokio::time::Instant::now() < deadline, "both children live");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let begun = read_records(&world);
    assert_eq!(
        begun.len(),
        4,
        "two parents and two children are open: {begun:?}"
    );
    // Settle B first, then A.
    std::fs::write(fence_b.join("release"), b"go").unwrap();
    let deadline = tokio::time::Instant::now() + LIMIT;
    while !read_records(&world)
        .iter()
        .any(|r| r.frames.iter().any(|f| matches!(f.body, Body::Child(_))))
    {
        assert!(tokio::time::Instant::now() < deadline, "B settled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::write(fence_a.join("release"), b"go").unwrap();
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 2, "{results:?}");

    let records = read_records(&world);
    assert_eq!(records.len(), 4);
    let begin = |r: &rustain::domain::models::work_record::Record| match &r.frames[0].body {
        Body::Begin(b) => b.clone(),
        other => panic!("first frame is begin, got {other:?}"),
    };
    let parents: Vec<_> = records
        .iter()
        .filter(|r| begin(r).agent.surface == Surface::Tui)
        .collect();
    let children: Vec<_> = records
        .iter()
        .filter(|r| begin(r).agent.surface == Surface::Subagent)
        .collect();
    assert_eq!((parents.len(), children.len()), (2, 2));
    assert_ne!(parents[0].frames[0].task, parents[1].frames[0].task);
    let grant = |r: &rustain::domain::models::work_record::Record| {
        begin(r)
            .authority
            .expect("the parent holds the coordinator grant")
            .token
    };
    assert_eq!(
        grant(parents[0]),
        grant(parents[1]),
        "one live coordinator grant"
    );
    for parent in &parents {
        assert_eq!(begin(parent).agent.parent_task, None);
        let settled: Vec<&String> = parent
            .frames
            .iter()
            .filter_map(|f| match &f.body {
                Body::Child(c) => Some(&c.child_id),
                _ => None,
            })
            .collect();
        assert_eq!(settled.len(), 1, "exactly its own child: {settled:?}");
        let own: Vec<_> = children
            .iter()
            .filter(|c| begin(c).agent.parent_task.as_ref() == Some(&parent.frames[0].task))
            .collect();
        assert_eq!(own.len(), 1, "one child links back to this parent");
        assert_eq!(
            &begin(own[0]).agent.id,
            settled[0],
            "its settlement is its own child's"
        );
        // The peer's own provider calls are unobserved: the child's record says so (an
        // incomplete end naming the `aux_call` gap), instead of claiming a measured zero.
        match &own[0].frames.last().unwrap().body {
            Body::End(end) => {
                assert!(
                    !end.complete,
                    "an external turn's cost is never claimed complete"
                );
                assert!(
                    end.gaps
                        .contains(&rustain::domain::models::work_record::Gap::AuxCall),
                    "{end:?}"
                );
            }
            other => panic!("last frame is end, got {other:?}"),
        }
        assert!(matches!(parent.frames.last().unwrap().body, Body::End(_)));
    }
    // No peer text, terminal bytes or environment value is in any record.
    let raw: String = std::fs::read_dir(world.sessions_dir.join("conv-24-5").join("work-record"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    assert!(!raw.contains("first") || !raw.contains("up\u{1e}"));

    // Negative control: an ungrouped /fanout invents no parent and writes no record.
    std::fs::write(fence_a.join("release"), b"go").unwrap();
    let _wave = world.fanout("acp seta 1 ungrouped", Vec::new());
    let _ = world.results().await;
    assert_eq!(
        read_records(&world).len(),
        4,
        "no parent was invented for an unbound fan-out"
    );
}

// ─────────────────────── AC2 restart · AC4 revocation · AC5 alias ───────────────────────

fn copy_tree(from: &Path, to: &Path) {
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(from)
        .arg(to)
        .status()
        .unwrap();
    assert!(status.success());
}

fn clear_dir(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
}

async fn reopen(
    review: &Path,
    data: &Path,
) -> rustain::infrastructure::subagent::authority_trust::AuthorityAdmission {
    let journal = Arc::new(NodeJournal::open_workspace(review).await.expect("journal"));
    rustain::infrastructure::subagent::authority_trust::admit_workspace_authority(
        review,
        data,
        journal,
        Arc::new(SystemClock::default()),
    )
    .await
}

/// AC2/W2 (restart): the host's durable authority state at the instant the first peer had
/// started (reservation journaled, nothing settled) is reopened through the production
/// startup admission. The reservation stays encumbered: the budget the live host had at that
/// instant is exactly what the restarted host has, not the pre-reservation total, and a
/// second reopen adds nothing back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_does_not_replenish_a_reserved_allowance() {
    use rustain::infrastructure::subagent::authority_trust::AdmissionStatus;
    let Some(abi) = landlock("a_restart_does_not_replenish_a_reserved_allowance") else {
        return;
    };
    let (_keep, fence) = fence_dir("acp245-w2r-");
    let world = World::start(
        abi,
        &[with_fence("hold", &fence)],
        Options {
            durable: true,
            ..Options::default()
        },
    )
    .await;
    let total = world.ledger.conservation(&world.root.id).unwrap().total;
    let _wave = world.fanout("acp hold 1 x", Vec::new());
    world.wait_output("first-update").await;
    assert_eq!(world.agents.started_count(), 1);
    let at_start = world.ledger.conservation(&world.root.id).unwrap();
    assert!(
        at_start.available.cost_micros < total.cost_micros,
        "the reservation is debited before the peer ran: {at_start:?}"
    );
    // The crash image: exactly what is durable now.
    let keep = world.tmp.clone();
    let (review, data) = (world.review_dir.clone(), world.data_dir.clone());
    let image = keep.path().join("image");
    std::fs::create_dir_all(&image).unwrap();
    copy_tree(&review, &image.join("review"));
    copy_tree(&data, &image.join("data"));
    std::fs::write(fence.join("release"), b"go").unwrap();
    let _ = world.results().await;
    drop(world);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The host "restarts" from the image.
    clear_dir(&review);
    clear_dir(&data);
    for entry in std::fs::read_dir(image.join("review")).unwrap().flatten() {
        copy_tree(&entry.path(), &review);
    }
    for entry in std::fs::read_dir(image.join("data")).unwrap().flatten() {
        copy_tree(&entry.path(), &data);
    }
    let reopened = reopen(&review, &data).await;
    assert_eq!(reopened.status, AdmissionStatus::VerifiedRestart);
    let after = reopened.ledger.conservation(&reopened.root.id).unwrap();
    assert_eq!(
        after.available, at_start.available,
        "no spend becomes available because the host restarted"
    );
    assert!(after.available.cost_micros < total.cost_micros);
    let unaccounted = after.available.cost_micros + after.consumed.cost_micros;
    assert!(
        unaccounted < total.cost_micros,
        "unknown exposure stays encumbered: {after:?}"
    );
    drop(reopened);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let again = reopen(&review, &data).await;
    assert_eq!(
        again.ledger.conservation(&again.root.id).unwrap().available,
        at_start.available,
        "a second reopen adds no credit"
    );
}

async fn child_agent(world: &World, prefix: &str) -> AgentId {
    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        if let Some(entry) = world
            .registry
            .list()
            .await
            .into_iter()
            .find(|e| e.agent_id.as_str().starts_with(prefix))
        {
            return entry.agent_id;
        }
        assert!(tokio::time::Instant::now() < deadline, "child registered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// AC4/W4: an approval given before the child's authority was revoked grants nothing: the
/// peer receives the cancelled outcome, never the allow option.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_after_revocation_grants_nothing() {
    let Some(abi) = landlock("an_approval_after_revocation_grants_nothing") else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile("ask", &["perm:edit:@cwd/seed.txt"])],
        Options {
            policy: AutoApprovePolicy::Ask,
            approval_wait: Duration::from_secs(60),
            ..Options::default()
        },
    )
    .await;
    let _wave = world.fanout("acp ask 1 go", Vec::new());
    let deadline = tokio::time::Instant::now() + LIMIT;
    let pending = loop {
        let pending = world
            .approval
            .pending_tool_requests(
                rustain::domain::services::approval_runtime::ReviewScope::AllTools,
            )
            .await;
        if let Some(first) = pending.first() {
            break first.clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "a decision pending");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let child = child_agent(&world, "fq.").await;
    world.ledger.revoke_scope(&child).expect("revoke the child");
    assert!(
        world
            .approval
            .resolve(
                &pending.id,
                rustain::domain::models::ApprovalOutcome::Once,
                PermissionResolution::Operator
            )
            .await
    );
    let _ = world.results().await;
    assert_eq!(ops_of(&world)[0], "op0=cancelled", "{:?}", ops_of(&world));
}

/// AC2/AC4: a child whose own grant was revoked cannot act through the broker even though its
/// coordinator still has capacity: its reads and writes are refused at the time of the action.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_child_cannot_act_through_the_broker() {
    let Some(abi) = landlock("a_revoked_child_cannot_act_through_the_broker") else {
        return;
    };
    let (_keep, fence) = fence_dir("acp245-rev-");
    let mut profile = script_profile(
        "rev",
        &[
            &format!("fence:{}", fence.display()),
            "read:@cwd/seed.txt",
            "write:@cwd/after.txt:x",
        ],
    );
    profile.read.push(fence.clone());
    let world = World::start(abi, &[profile], Options::default()).await;
    let _wave = world.fanout("acp rev 1 go", Vec::new());
    let child = child_agent(&world, "fq.").await;
    // The peer is running (and held at the fence) before its grant is revoked.
    let deadline = tokio::time::Instant::now() + LIMIT;
    while world.agents.started_count() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "the peer started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    world.ledger.revoke_scope(&child).expect("revoke the child");
    std::fs::write(fence.join("release"), b"go").unwrap();
    let _ = world.results().await;
    let ops = ops_of(&world);
    assert!(
        ops[1].starts_with("op1=err:"),
        "a revoked child's read: {ops:?}"
    );
    assert!(
        ops[2].starts_with("op2=err:"),
        "a revoked child's write: {ops:?}"
    );
    assert!(world.patches().is_empty());
}

/// AC5/W5: a link out of the checkout is not followed, a directory replaced by a link between
/// approval and the write does not redirect the write, and nothing outside the spoke's
/// workspace is read or changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn aliases_and_retargeted_paths_never_leave_the_workspace() {
    let Some(abi) = landlock("aliases_and_retargeted_paths_never_leave_the_workspace") else {
        return;
    };
    let outside = tempfile::Builder::new()
        .prefix("acp245-alias-")
        .tempdir_in("/tmp")
        .unwrap();
    let outside_dir = std::fs::canonicalize(outside.path()).unwrap();
    let world = World::start(
        abi,
        &[
            script_profile("alias", &["read:@cwd/evil.txt"]),
            script_profile("retarget", &["pwd", "write:@cwd/sub/new.txt:ESCAPED"]),
        ],
        Options {
            policy: AutoApprovePolicy::Ask,
            approval_wait: Duration::from_secs(60),
            ..Options::default()
        },
    )
    .await;
    let _reviewer = world.reviewer(|tool, _| if tool == "Read" { once() } else { None });
    let _wave = world.fanout("acp alias 1 go", Vec::new());
    let _ = world.results().await;
    let all = world.outputs().into_values().collect::<Vec<_>>().join("|");
    assert!(all.contains("op0=err:"), "{all}");
    assert!(
        !all.contains("root:"),
        "the link target's content never leaves: {all}"
    );

    let seen: std::collections::BTreeSet<String> = world.outputs().into_keys().collect();
    let _wave = world.fanout("acp retarget 1 go", Vec::new());
    let deadline = tokio::time::Instant::now() + LIMIT;
    let (cwd, pending) = loop {
        let text = fresh_outputs(&world, &seen);
        let pending = world
            .approval
            .pending_tool_requests(
                rustain::domain::services::approval_runtime::ReviewScope::AllTools,
            )
            .await;
        if let (Some(rest), Some(first)) = (text.split("op0=").nth(1), pending.first()) {
            break (
                PathBuf::from(rest.split('\u{1e}').next().unwrap()),
                first.clone(),
            );
        }
        assert!(tokio::time::Instant::now() < deadline, "write pending");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    // After the approval was requested and before it is given, the directory becomes a link.
    std::fs::rename(cwd.join("sub"), cwd.join("sub.moved")).unwrap();
    std::os::unix::fs::symlink(&outside_dir, cwd.join("sub")).unwrap();
    world
        .approval
        .resolve(
            &pending.id,
            rustain::domain::models::ApprovalOutcome::Once,
            PermissionResolution::Operator,
        )
        .await;
    let _ = world.results().await;
    assert!(
        !outside_dir.join("new.txt").exists(),
        "the write followed the retargeted link out of the workspace"
    );
    let all = fresh_outputs(&world, &seen);
    assert!(all.contains("op1=err:"), "{all}");
}

// ───────────────────────────── review round 1 witnesses ─────────────────────────────

async fn wait_pending(
    world: &World,
) -> rustain::domain::services::approval_runtime::PendingApprovalMeta {
    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        let pending = world
            .approval
            .pending_tool_requests(
                rustain::domain::services::approval_runtime::ReviewScope::AllTools,
            )
            .await;
        if let Some(first) = pending.first() {
            return first.clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "a decision pending");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A: a peer's checkout patch is never the human's own: under the production merge-back policy
/// (user-originated patches merge without review) it still waits for the operator and the
/// workspace is unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_external_patch_is_never_auto_merged() {
    let Some(abi) = landlock("an_external_patch_is_never_auto_merged") else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile(
            "writer",
            &["write:@cwd/merged.txt:peer-change"],
        )],
        Options::default(),
    )
    .await;
    let _wave = world.fanout("acp writer 1 go", Vec::new());
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    assert_eq!(world.patches().len(), 1, "the change is held as a patch");
    assert!(
        !world.source.join("merged.txt").exists(),
        "the peer's change reached the real workspace without review"
    );
}

/// B: an approved terminal runs under the profile's own ceilings: exactly its listed variables
/// (no host variable), no network even when the session's own policy allows it, no descendant
/// left behind, and output bounded while it is read (a single huge line never sits in memory
/// beyond the negotiated limit).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_keeps_to_the_profile_ceilings() {
    use std::net::TcpListener;
    let Some(abi) = landlock("a_terminal_keeps_to_the_profile_ceilings") else {
        return;
    };
    // The terminal's own network ceiling is one more seccomp filter than the host has.
    let own_filters: u32 = std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("Seccomp_filters:"))
        .map_or(0, |n| n.trim().parse().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let connect = format!(
        "term:(exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo CONNECTED || echo OFFLINE; \
         grep -E '^Seccomp_filters:' /proc/self/status"
    );
    let mut profile = script_profile(
        "ceil",
        &[
            "term:echo \"L=$LISTED C=${CARGO_MANIFEST_DIR:-none} H=${HOME:-none}\"",
            "termwait",
            "termout",
            &connect,
            "termwait",
            "termout",
            "term:sleep 300 & echo bg=$!",
            "termwait",
            "termout",
            "term:head -c 3000000 /dev/zero | tr '\\0' a",
            "termwait",
            "termout",
        ],
    );
    profile.env = vec![("LISTED", "yes")];
    let world = World::start(
        abi,
        &[profile],
        Options {
            policy: AutoApprovePolicy::Ask,
            network: true,
            plain_tools: true,
            ..Options::default()
        },
    )
    .await;
    let _reviewer = world.reviewer(|tool, _| if tool == "Bash" { once() } else { reject() });
    let _wave = world.fanout("acp ceil 1 go", Vec::new());
    let results = world.results().await;
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    let ops = ops_of(&world);
    assert!(
        ops[2].contains("L=yes C=none H=none"),
        "only the profile's variables: {ops:?}"
    );
    assert!(
        ops[5].contains("OFFLINE")
            && !ops[5].contains("CONNECTED")
            && ops[5].contains(&format!("Seccomp_filters:\t{}", own_filters + 1)),
        "{ops:?}"
    );
    let pid: i32 = ops[8]
        .split("bg=")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("a background pid: {ops:?}"));
    assert!(
        pid_gone(pid),
        "a background descendant outlived its terminal: {ops:?}"
    );
    let high_water = rustain::adapters::toolset_adapter::EXTERNAL_READ_HIGH_WATER
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        (1..=68).contains(&high_water),
        "no single read held more than the negotiated limit (64 + slack): {high_water}"
    );
    assert!(ops[11].len() < 200, "bounded output: {}", ops[11].len());
    drop(listener);
}

/// C: a started peer's reservation is spent, never refunded, whatever its exit; only a launch
/// that failed before exec refunds (the F witness below proves the refund side).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_started_peer_that_disconnects_keeps_its_reservation() {
    let Some(abi) = landlock("a_started_peer_that_disconnects_keeps_its_reservation") else {
        return;
    };
    let mut dies = Profile::new("dies", &["exit-after-update"]);
    dies.fs_read = true;
    let world = World::start(
        abi,
        &[dies],
        Options {
            root_budget: Some(funded_for(2, 1)),
            ..Options::default()
        },
    )
    .await;
    let spec = rustain::adapters::tui::fanout_spec::parse_fanout(Some("acp dies 2 go")).unwrap();
    let mut request = rustain::adapters::tui::fanout_spec::to_request(&spec, "m").unwrap();
    request.concurrency = 1;
    request.session_id = Some("conv-24-5".into());
    let _wave = world.run_request(request);
    let results = world.results().await;
    assert_eq!(world.agents.started_count(), 1, "{results:?}");
    assert_eq!(failed(&results), 2, "{results:?}");
}

/// F: a grant revoked during launch setup (after hashing, scratch and sandbox, before the
/// spawn) starts nothing, and that pre-exec failure refunds the allowance to the next spoke.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_revoked_during_setup_never_execs_and_refunds() {
    let Some(abi) = landlock("a_launch_revoked_during_setup_never_execs_and_refunds") else {
        return;
    };
    let mut quiet = Profile::new("quiet", &["script", "say:ok"]);
    quiet.fs_read = true;
    let world = World::start(
        abi,
        &[quiet],
        Options {
            root_budget: Some(funded_for(2, 1)),
            ..Options::default()
        },
    )
    .await;
    let revoked = Arc::new(parking_lot::Mutex::new(None::<String>));
    {
        let (ledger, revoked) = (world.ledger.clone(), revoked.clone());
        world.agents.on_before_spawn(Arc::new(move |agent| {
            let mut first = revoked.lock();
            if first.is_none() {
                *first = Some(agent.to_owned());
                let _ = ledger.revoke_scope(&AgentId::parse(agent).expect("agent id"));
            }
        }));
    }
    let spec = rustain::adapters::tui::fanout_spec::parse_fanout(Some("acp quiet 2 go")).unwrap();
    let mut request = rustain::adapters::tui::fanout_spec::to_request(&spec, "m").unwrap();
    request.concurrency = 1;
    request.session_id = Some("conv-24-5".into());
    let _wave = world.run_request(request);
    let results = world.results().await;
    let first = revoked.lock().clone().expect("a launch reached the spawn");
    let first_result = results
        .iter()
        .find(|(id, _)| id.as_str() == first)
        .map(|(_, r)| r)
        .expect("the revoked spoke has a result");
    assert!(
        matches!(first_result, SpokeResult::Failed { .. }),
        "{results:?}"
    );
    assert_eq!(
        world.agents.started_count(),
        1,
        "only the second spoke started: {results:?}"
    );
    assert_eq!(
        external_spoke_count(&results),
        1,
        "the refund funded the second: {results:?}"
    );
}

/// D: an approval that arrives after the grant was revoked changes nothing: no byte is written
/// and no command runs, for a write and for a terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_revoked_while_a_request_is_pending_changes_nothing() {
    let Some(abi) = landlock("a_grant_revoked_while_a_request_is_pending_changes_nothing") else {
        return;
    };
    for (profile, ops) in [
        ("late-write", "write:@cwd/late.txt:x"),
        ("late-term", "term:touch late-marker.txt"),
    ] {
        let world = World::start(
            abi,
            &[script_profile(profile, &[ops])],
            Options {
                policy: AutoApprovePolicy::Ask,
                approval_wait: Duration::from_secs(60),
                ..Options::default()
            },
        )
        .await;
        let _wave = world.fanout(&format!("acp {profile} 1 go"), Vec::new());
        let pending = wait_pending(&world).await;
        let child = child_agent(&world, "fq.").await;
        world.ledger.revoke_scope(&child).expect("revoke");
        assert!(
            world
                .approval
                .resolve(
                    &pending.id,
                    rustain::domain::models::ApprovalOutcome::Once,
                    PermissionResolution::Operator
                )
                .await
        );
        let _ = world.results().await;
        let ops = ops_of(&world);
        if profile == "late-write" {
            assert!(ops[0].starts_with("op0=err:"), "{profile}: {ops:?}");
        }
        // (A terminal's handle exists once the pipeline admitted it; what must not exist is
        // the command's effect.)
        assert!(
            world.patches().is_empty(),
            "{profile}: nothing changed: {:?}",
            world.patches()
        );
    }
}

/// E: a peer that could not be proved gone is a failure even when the attempt was cancelled
/// or timed out; the orderly outcomes are never published over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unproved_stop_outranks_cancel_and_deadline() {
    let Some(abi) = landlock("an_unproved_stop_outranks_cancel_and_deadline") else {
        return;
    };
    for by_deadline in [false, true] {
        let (_keep, fence) = fence_dir("acp245-e-");
        let mut profile = with_fence("hold", &fence);
        if by_deadline {
            profile.runtime_secs = Some(1);
        }
        let world = World::start(abi, &[profile], Options::default()).await;
        world.agents.inject_stop_failure(true);
        let wave = world.fanout("acp hold 1 go", Vec::new());
        world.wait_output("first-update").await;
        if !by_deadline {
            wave.cancel.cancel();
        }
        let results = world.results().await;
        assert_eq!(failed(&results), 1, "deadline={by_deadline}: {results:?}");
        assert_eq!(
            cancelled(&results),
            0,
            "deadline={by_deadline}: {results:?}"
        );
        let records = world.agents.attempt_records();
        assert_eq!(
            format!("{:?}", records[0].end),
            "Failed(ContainmentUnproved)",
            "deadline={by_deadline}"
        );
    }
}

/// G: a cancelled dispatch group is recorded as cancelled, never completed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_group_is_never_recorded_completed() {
    use rustain::domain::models::work_record::{Body, EndOutcome, Surface};
    let Some(abi) = landlock("a_cancelled_group_is_never_recorded_completed") else {
        return;
    };
    let (_keep, fence) = fence_dir("acp245-g-");
    let world = World::start(
        abi,
        &[with_fence("hold", &fence)],
        Options {
            record: true,
            ..Options::default()
        },
    )
    .await;
    let wave = world.fanout("acp-group hold 1 1 go", Vec::new());
    world.wait_output("first-update").await;
    wave.cancel.cancel();
    let _ = world.results().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let records = read_records(&world);
    let parent = records
        .iter()
        .find(|r| matches!(&r.frames[0].body, Body::Begin(b) if b.agent.surface == Surface::Tui))
        .expect("the group's parent record");
    match &parent.frames.last().unwrap().body {
        Body::End(end) => assert_eq!(end.outcome, EndOutcome::Cancelled, "{end:?}"),
        other => panic!("the parent record ends: {other:?}"),
    }
}

/// K: the child's own record carries the decisions of its brokered work and the peer's own
/// enforced sandbox (read-only, offline), not the coordinator's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_child_record_has_its_decisions_and_the_peers_sandbox() {
    use rustain::domain::models::work_record::{Body, PolicyClass, Surface};
    let Some(abi) = landlock("the_child_record_has_its_decisions_and_the_peers_sandbox") else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile("decide", &["term:echo decided"])],
        Options {
            policy: AutoApprovePolicy::Ask,
            record: true,
            ..Options::default()
        },
    )
    .await;
    let _reviewer = world.reviewer(|tool, _| if tool == "Bash" { once() } else { reject() });
    let _wave = world.fanout("acp-group decide 1 1 go", Vec::new());
    let _ = world.results().await;
    let records = read_records(&world);
    let child = records
        .iter()
        .find(
            |r| matches!(&r.frames[0].body, Body::Begin(b) if b.agent.surface == Surface::Subagent),
        )
        .expect("the child record");
    let Body::Begin(begin) = &child.frames[0].body else {
        unreachable!()
    };
    // The recorded facts are the peer's prepared grants: a private writable scratch root
    // (and the fixed devices), the profile's read grants, no network.
    assert_eq!(
        begin.sandbox.policy,
        PolicyClass::WorkspaceWrite,
        "{begin:?}"
    );
    let scratch_depth = world.scratch.components().count() + 1;
    assert!(
        begin.sandbox.roots.iter().any(|r| {
            r.kind == rustain::domain::models::work_record::RootKind::Temp
                && usize::from(r.depth) == scratch_depth
        }),
        "the private scratch directory is the writable root: {begin:?}"
    );
    let usr_lib = rustain::domain::models::work_record::root_for(
        Path::new("/usr/lib"),
        rustain::domain::models::work_record::RootKind::Configured,
    );
    assert!(
        begin.sandbox.read_only.contains(&usr_lib),
        "the profile's read grants are the read-only roots: {begin:?}"
    );
    assert!(
        !begin.sandbox.network && begin.sandbox.enforcing,
        "{begin:?}"
    );
    assert!(
        child
            .frames
            .iter()
            .any(|f| matches!(f.body, Body::Decision(_))),
        "the brokered command's decision is in the child's record"
    );
}

/// J: the operator's confirmed total, not the typed one, is what dispatches.
#[test]
fn the_confirmed_total_reaches_external_requests() {
    use rustain::adapters::tui::fanout_spec::{parse_fanout, to_request};
    let mut ungrouped = parse_fanout(Some("acp p 5 go")).unwrap();
    ungrouped.apply_confirmed_total(2);
    assert_eq!(to_request(&ungrouped, "m").unwrap().spokes.len(), 2);
    let mut grouped = parse_fanout(Some("acp-group p 2 3 go")).unwrap();
    grouped.apply_confirmed_total(4);
    let request = to_request(&grouped, "m").unwrap();
    assert_eq!(request.spokes.len(), 4);
    assert_eq!(request.groups.len(), 2);
    // A total that does not divide evenly keeps every confirmed spoke (5 into 2 groups).
    let mut uneven = parse_fanout(Some("acp-group p 2 3 go")).unwrap();
    uneven.apply_confirmed_total(5);
    let request = to_request(&uneven, "m").unwrap();
    assert_eq!(request.spokes.len(), 5);
    let sizes: Vec<usize> = request.groups.iter().map(|g| g.spokes.len()).collect();
    assert_eq!(sizes, vec![3, 2]);
}

// ───────────────────────────── review round 2 witnesses ─────────────────────────────

/// Processes whose command line is `sleep <n>` (test-owned detached children).
fn sleepers(n: u32, marker: &str) -> Vec<i32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        // Identity: the right command line AND this test's private environment marker.
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let tagged = environ
            .split(|b| *b == 0)
            .any(|var| var == format!("ACP245_DETACH_MARK={marker}").as_bytes());
        if cmd.starts_with(format!("sleep\0{n}\0").as_bytes()) && tagged && !pid_gone(pid) {
            found.push(pid);
        }
    }
    found
}

/// T1-3: a descendant that tries to leave its terminal's session (`setsid`) cannot: the detach
/// fails, so nothing of the command outlives it. (Prevention, not a scan: with the filter
/// removed the sleeper survives in its own session.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_detaching_descendant_cannot_outlive_its_terminal() {
    let Some(abi) = landlock("a_detaching_descendant_cannot_outlive_its_terminal") else {
        return;
    };
    let n = 40_000 + std::process::id() % 20_000;
    let marker: &'static str = Box::leak(format!("{}-{n}", std::process::id()).into_boxed_str());
    let mut detach = script_profile(
        "detach",
        &[
            &format!("term:setsid -f sleep {n} >/dev/null 2>&1; echo detached-attempted"),
            "termwait",
            "termout",
        ],
    );
    detach.env = vec![("ACP245_DETACH_MARK", marker)];
    let world = World::start(
        abi,
        &[detach],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    let _reviewer = world.reviewer(|tool, _| if tool == "Bash" { once() } else { reject() });
    let _wave = world.fanout("acp detach 1 go", Vec::new());
    let results = world.results().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The spoke succeeded and its terminal ran the detach attempt before survivors are looked for.
    assert_eq!(external_spoke_count(&results), 1, "{results:?}");
    assert!(
        ops_of(&world)[2].contains("detached-attempted"),
        "the detach was attempted: {:?}",
        ops_of(&world)
    );
    let survivors = sleepers(n, marker);
    for pid in &survivors {
        // SAFETY: cleanup of a process verified above by command line and private marker.
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    assert!(
        survivors.is_empty(),
        "a detached descendant survived: {survivors:?} {results:?}"
    );
}

/// T1-4: a terminal whose process group cannot be proved empty is unproved: its release fails
/// and keeps the handle, and the attempt ends `ContainmentUnproved` (never an orderly end).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unproved_terminal_stop_fails_release_and_the_attempt() {
    let Some(abi) = landlock("an_unproved_terminal_stop_fails_release_and_the_attempt") else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile(
            "stubborn",
            &["term:echo hi", "termwait", "termrelease"],
        )],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    world.agents.inject_group_present(true);
    let _reviewer = world.reviewer(|tool, _| if tool == "Bash" { once() } else { reject() });
    let _wave = world.fanout("acp stubborn 1 go", Vec::new());
    let results = world.results().await;
    let ops = ops_of(&world);
    assert!(ops[2].starts_with("op2=err:"), "release must fail: {ops:?}");
    assert_eq!(failed(&results), 1, "{results:?}");
    assert_eq!(
        format!("{:?}", world.agents.attempt_records()[0].end),
        "Failed(ContainmentUnproved)"
    );
}

/// T1-5: output captured before a revocation is not disclosed after it; kill and release
/// still work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn captured_terminal_output_is_not_disclosed_after_revocation() {
    let Some(abi) = landlock("captured_terminal_output_is_not_disclosed_after_revocation") else {
        return;
    };
    let (_keep, fence) = fence_dir("acp245-t15-");
    let mut profile = script_profile(
        "late-read",
        &[
            "term:echo CAPTURED-SECRET",
            "termwait",
            &format!("fence:{}", fence.display()),
            "termout",
            "termkill",
            "termrelease",
        ],
    );
    profile.read.push(fence.clone());
    let world = World::start(
        abi,
        &[profile],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    let _reviewer = world.reviewer(|tool, _| if tool == "Bash" { once() } else { reject() });
    let _wave = world.fanout("acp late-read 1 go", Vec::new());
    let child = child_agent(&world, "fq.").await;
    // The command has run and been waited for; the peer is held at the fence.
    let deadline = tokio::time::Instant::now() + LIMIT;
    while world.agents.started_count() == 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    world.ledger.revoke_scope(&child).expect("revoke");
    std::fs::write(fence.join("release"), b"go").unwrap();
    let _ = world.results().await;
    let ops = ops_of(&world);
    assert!(
        ops[3].starts_with("op3=err:"),
        "no bytes after revocation: {ops:?}"
    );
    assert!(!ops.join("|").contains("CAPTURED-SECRET"), "{ops:?}");
    assert!(ops[4].starts_with("op4=ok"), "kill stays possible: {ops:?}");
    assert!(
        ops[5].starts_with("op5=ok"),
        "release stays possible: {ops:?}"
    );
}

// ───────────────────────────── review round 3 witnesses ─────────────────────────────

/// F1: releasing an ACTIVE terminal whose group stays present past the probe is unproved: the
/// verdict survives the cancellation, release fails, and the attempt is `ContainmentUnproved`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_active_terminal_whose_group_survives_its_release_is_unproved() {
    let Some(abi) = landlock("an_active_terminal_whose_group_survives_its_release_is_unproved")
    else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile("active", &["term:sleep 300", "termrelease"])],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    world.agents.inject_group_present(true);
    let _reviewer = world.reviewer(|tool, _| if tool == "Bash" { once() } else { reject() });
    let _wave = world.fanout("acp active 1 go", Vec::new());
    let results = world.results().await;
    let ops = ops_of(&world);
    assert!(ops[1].starts_with("op1=err:"), "release must fail: {ops:?}");
    assert_eq!(failed(&results), 1, "{results:?}");
    assert_eq!(
        format!("{:?}", world.agents.attempt_records()[0].end),
        "Failed(ContainmentUnproved)"
    );
}

/// F3: only `ESRCH` proves a process group gone.
#[test]
fn only_a_missing_group_proves_absence() {
    use rustain::adapters::toolset_adapter::group_absent_for_test;
    assert!(group_absent_for_test(-1, libc::ESRCH));
    assert!(
        !group_absent_for_test(-1, libc::EPERM),
        "EPERM proves nothing"
    );
    assert!(!group_absent_for_test(0, 0), "a live group");
}

/// F4: a denied terminal create leaves no ceiling entry behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn denied_terminal_creates_leave_no_ceiling_entries() {
    let Some(abi) = landlock("denied_terminal_creates_leave_no_ceiling_entries") else {
        return;
    };
    let (_keep, fence) = fence_dir("acp245-f4-");
    let mut profile = script_profile(
        "denials",
        &[
            "term:echo a",
            "term:echo b",
            "term:echo c",
            &format!("fence:{}", fence.display()),
        ],
    );
    profile.read.push(fence.clone());
    let world = World::start(
        abi,
        &[profile],
        Options {
            policy: AutoApprovePolicy::Ask,
            ..Options::default()
        },
    )
    .await;
    let _reviewer = world.reviewer(|_, _| reject());
    let _wave = world.fanout("acp denials 1 go", Vec::new());
    // The peer is held at the fence, alive, after its three denied creates.
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(
        world.agents.pending_ceiling_entries(),
        0,
        "denied creates left entries for the attempt's lifetime"
    );
    std::fs::write(fence.join("release"), b"go").unwrap();
    let _ = world.results().await;
    let ops = ops_of(&world);
    assert!(ops[..3].iter().all(|op| op.contains("=err:")), "{ops:?}");
}

/// F5: a launch whose pre-exec restriction fails leaves no child record that claims enforced
/// confinement (the record's `begin` is written only after the spawn succeeded).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_preexec_leaves_no_claim_of_enforcement() {
    use rustain::domain::models::work_record::{Body, Surface};
    let Some(abi) = landlock("a_failed_preexec_leaves_no_claim_of_enforcement") else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile("never", &["say:never"])],
        Options {
            record: true,
            ..Options::default()
        },
    )
    .await;
    world.agents.inject_preexec_failure(true);
    let _wave = world.fanout("acp-group never 1 1 go", Vec::new());
    let results = world.results().await;
    assert_eq!(failed(&results), 1, "{results:?}");
    assert_eq!(world.agents.started_count(), 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    for record in read_records(&world) {
        if let Body::Begin(begin) = &record.frames[0].body {
            assert!(
                !(begin.agent.surface == Surface::Subagent && begin.sandbox.enforcing),
                "a child record claims enforcement that never happened: {begin:?}"
            );
        }
    }
}

/// F6: selecting a range reads the file once without storing its lines: allocation is bounded
/// by the selection, not by the file.
#[test]
fn a_ranged_read_does_not_materialize_the_file_lines() {
    let text = "x\n".repeat(2_000_000);
    let before = ALLOCATED.with(std::cell::Cell::get);
    let selected =
        rustain::adapters::toolset_adapter::select_raw_text(&text, 1, Some(1), 1 << 20).unwrap();
    let used = ALLOCATED.with(std::cell::Cell::get) - before;
    assert_eq!(selected, "x");
    assert!(
        used < 4096,
        "{used} bytes allocated for a one-line selection"
    );
}

/// F7: a whole-file read without a limit is the exact text (a million-and-one line file), and
/// a selection above the response cap is an explicit error, never a truncated success.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_whole_file_read_is_exact_or_an_explicit_error() {
    let Some(abi) = landlock("a_whole_file_read_is_exact_or_an_explicit_error") else {
        return;
    };
    let world = World::start(
        abi,
        &[script_profile(
            "whole",
            &["readlen:@cwd/many-lines.txt", "readlen:@cwd/huge.txt"],
        )],
        Options {
            big_files: true,
            ..Options::default()
        },
    )
    .await;
    let _wave = world.fanout("acp whole 1 go", Vec::new());
    let _ = world.results().await;
    let ops = ops_of(&world);
    assert_eq!(
        ops[0], "op0=ok:len=1000001",
        "the exact text, every line: {}",
        ops[0]
    );
    assert!(
        ops[1].starts_with("op1=err:"),
        "explicit size error: {}",
        &ops[1][..20]
    );
}
