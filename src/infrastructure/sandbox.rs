//! Story 23.1 — the one sandbox resolver (ADR-23-1-01 §4, §6).
//!
//! [`resolve_sandbox`] is the only place that binds a sandbox in production:
//! the TUI, `ask`, ACP and daemon roots call it with the probed host
//! ([`SandboxProbe::detect`]); tests inject the probe.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::adapters::sandbox::NoOpSandbox;
use crate::adapters::sandbox::macos::{MacosApplier, MacosRefusal, MacosSandbox, translate};
use crate::domain::models::sandbox::{SandboxPolicy, SandboxScope, SandboxSession, SandboxStatus};
use crate::domain::models::{AppConfig, PermissionMode};
use crate::domain::ports::SandboxManager;
use crate::infrastructure::utils::env_var_trimmed;

/// Host locations that feed the writable set and the deny set.
#[derive(Clone, Debug, Default)]
pub struct HostPaths {
    pub home: Option<PathBuf>,
    /// `/tmp`, `$TMPDIR`, `/dev/shm`.
    pub temp_dirs: Vec<PathBuf>,
    /// `/dev/null`, `/dev/zero`, … (file-scoped rules).
    pub device_files: Vec<PathBuf>,
    /// Toolchain caches (ADR-23-1-01 owner decision 2): `$XDG_CACHE_HOME` or
    /// `~/.cache`, cargo `registry`, `git`, `.package-cache`, and `~/.npm`.
    pub cache_dirs: Vec<PathBuf>,
    /// rustain's credential store: `data_dir()/auth.json`.
    pub credential_files: Vec<PathBuf>,
    /// Directories no tool command may read that are not credentials: the same-user session
    /// registry. They are denied like `[sandbox].deny_read` entries, so an unprotectable one
    /// raises no credential alarm and touches neither the OAuth nor the tool-output checks.
    pub private_dirs: Vec<PathBuf>,
}

impl HostPaths {
    /// The paths no tool command may read under `data_dir`: the credential store and its
    /// temporary, and the session-store namespace. Sessions are private data, and any
    /// offloaded tool output a feature-enabled build left there stays protected in every build.
    pub fn credential_paths(data_dir: &Path) -> Vec<PathBuf> {
        vec![
            data_dir.join("auth.json"),
            data_dir.join("auth.json.tmp"),
            data_dir.join("session-stores"),
            // Story 27.2: the output of owned background tasks stays with its owner's tools.
            data_dir.join(crate::infrastructure::subagent::spool::PROTECTED_DIR),
        ]
    }

    /// The running host's paths.
    pub fn detect() -> Self {
        let home = dirs::home_dir();
        let mut temp_dirs = vec![PathBuf::from("/tmp")];
        if let Some(tmp) = env_var_trimmed("TMPDIR") {
            temp_dirs.push(PathBuf::from(tmp));
        }
        temp_dirs.push(PathBuf::from("/dev/shm"));
        // No `/dev/tty`: commands run in their own session without a
        // controlling terminal (review M1).
        let device_files = [
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        let mut cache_dirs = Vec::new();
        if let Some(xdg) = env_var_trimmed("XDG_CACHE_HOME") {
            cache_dirs.push(PathBuf::from(xdg));
        } else if let Some(home) = &home {
            cache_dirs.push(home.join(".cache"));
        }
        let cargo_home = env_var_trimmed("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".cargo")));
        if let Some(cargo) = cargo_home {
            for sub in ["registry", "git", ".package-cache"] {
                cache_dirs.push(cargo.join(sub));
            }
        }
        if let Some(home) = &home {
            cache_dirs.push(home.join(".npm"));
        }
        // The store and the temporary file it is written through before the
        // rename (review L2).
        let mut credential_files = crate::infrastructure::paths::data_dir_path()
            .map(|dir| Self::credential_paths(&dir))
            .unwrap_or_default();
        // Story 23.11: the MCP OAuth subtree (grants, staging, leases) is denied
        // to tool and stdio children as a whole, including files created later,
        // in every build (a default build must still protect an opt-in build's grants).
        if let Ok(root) = crate::infrastructure::paths::mcp_oauth_root() {
            credential_files.push(root);
        }
        // Story 26.3: the paired conversation's private sender attempts. A tool child
        // that could rewrite them could erase an uncertainty the operator is shown.
        if let Ok(root) = crate::infrastructure::paths::conversation_root() {
            credential_files.push(root);
        }
        // Story 27.1: the same-user session registry holds every session's signing seed.
        // A tool child that could read one could speak as that session while it lives.
        #[cfg(target_os = "linux")]
        let mut private_dirs = Vec::new();
        #[cfg(not(target_os = "linux"))]
        let private_dirs = Vec::new();
        #[cfg(target_os = "linux")]
        if let Ok(base) = crate::adapters::local_sessions::registry::base_path() {
            private_dirs.push(base);
        }
        Self {
            home,
            temp_dirs,
            device_files,
            cache_dirs,
            credential_files,
            private_dirs,
        }
    }
}

/// What the Landlock probe found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LandlockProbe {
    Available { abi: u32 },
    Unavailable { reason: String },
    NotSupported { os: String },
}

impl LandlockProbe {
    /// Probe the running kernel and build.
    pub fn detect() -> Self {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        {
            match crate::adapters::sandbox::LandlockSandbox::probe() {
                Ok(abi) => LandlockProbe::Available { abi },
                Err(reason) => LandlockProbe::Unavailable { reason },
            }
        }
        #[cfg(all(target_os = "linux", not(feature = "sandbox")))]
        {
            LandlockProbe::Unavailable {
                reason: NOT_BUILT.to_string(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            LandlockProbe::NotSupported {
                os: std::env::consts::OS.to_string(),
            }
        }
    }
}

/// What the macOS probe found (Story 23.16).
///
/// `NotSupported` is the dormant state: no applier is built (this slice ships
/// none, and [`MacosProbe::detect`] always reports it), so a macOS host behaves
/// as before. The other three model a feature-enabled build (Story 23.5):
/// `auto` either enforces or refuses tool commands, never runs them unconfined.
#[derive(Clone, Debug, Default)]
pub enum MacosProbe {
    /// No applier in this build or the feature is off.
    #[default]
    NotSupported,
    /// A working applier whose self-check passed.
    Available {
        /// The mechanism's name as shown to the user.
        mechanism: String,
        applier: Arc<dyn MacosApplier>,
    },
    /// No mechanism exists on this host.
    Unavailable { reason: String },
    /// A mechanism exists but its self-check failed.
    SelfCheckFailed { reason: String },
}

impl MacosProbe {
    /// The running build. Dormant until Story 23.5 supplies an applier.
    pub fn detect() -> Self {
        MacosProbe::NotSupported
    }
}

const NOT_BUILT: &str = "this build does not include the `sandbox` feature";

/// The probe seam of [`resolve_sandbox`] (pattern: `ChildHandle::open_with`).
#[derive(Clone, Debug)]
pub struct SandboxProbe {
    pub landlock: LandlockProbe,
    pub host: HostPaths,
    /// Consulted only where Landlock does not exist (`LandlockProbe::NotSupported`).
    pub macos: MacosProbe,
    /// Test seam: the Landlock `pre_exec` check sees a not-enforced status.
    #[doc(hidden)]
    pub inject_not_enforced: bool,
}

impl SandboxProbe {
    /// The running host.
    pub fn detect() -> Self {
        Self {
            landlock: LandlockProbe::detect(),
            host: HostPaths::detect(),
            inject_not_enforced: false,
            macos: MacosProbe::detect(),
        }
    }
}

/// A bound sandbox: the manager, the policy for the requested mode, and the
/// session facts (scope and status).
#[derive(Clone)]
pub struct ResolvedSandbox {
    pub manager: Arc<dyn SandboxManager>,
    pub policy: SandboxPolicy,
    pub session: SandboxSession,
    /// `[tool_output] offload_threshold_bytes`; `None` keeps the default.
    pub tool_output_threshold: Option<usize>,
}

impl std::fmt::Debug for ResolvedSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedSandbox")
            .field("manager", &self.manager.kind())
            .field("policy", &self.policy)
            .field("session", &self.session)
            .finish()
    }
}

impl ResolvedSandbox {
    /// The sandbox configured off: NoOp, `Permissive`.
    pub fn off() -> Self {
        Self {
            manager: Arc::new(NoOpSandbox),
            policy: SandboxPolicy::Permissive,
            session: SandboxSession::off(),
            tool_output_threshold: None,
        }
    }

    /// A fresh manager slot holding this manager.
    pub fn slot(&self) -> Arc<arc_swap::ArcSwap<Arc<dyn SandboxManager>>> {
        Arc::new(arc_swap::ArcSwap::from_pointee(Arc::clone(&self.manager)))
    }

    /// A fresh shared policy cell holding this policy.
    pub fn policy_cell(&self) -> Arc<tokio::sync::RwLock<SandboxPolicy>> {
        Arc::new(tokio::sync::RwLock::new(self.policy.clone()))
    }
}

impl ResolvedSandbox {
    /// Share the enforced workspace binding with host-owned checkpoint storage.
    pub(crate) fn bind_workspace_storage(
        &self,
        storage: crate::adapters::filesystem::FileSystemStorage,
        security: Arc<dyn crate::domain::ports::SecurityPort>,
        address: &crate::infrastructure::session_store::SessionStoreAddress,
    ) -> anyhow::Result<crate::adapters::filesystem::FileSystemStorage> {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        if let Some(binding) =
            crate::adapters::workspace_worker::WorkspaceBinding::of(self.manager.as_ref())
        {
            let checked = binding.checked_for_store(address)?;
            let storage = storage.with_file_worker(checked)?;
            binding.bind_skill_reads(security);
            #[cfg(feature = "tool-output-offload")]
            return self.enable_tool_output_offload(storage, address);
            #[cfg(not(feature = "tool-output-offload"))]
            return Ok(storage);
        }
        #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
        let _ = (security, address);
        // No enforcing storage binding: a tool process could read or rewrite the store, so
        // neither writing nor reading offloaded output is enabled. Results stay inline.
        #[cfg(feature = "tool-output-offload")]
        tracing::warn!(
            target: "rustain::sandbox",
            "tool-output offload is unavailable: no enforcing storage binding on this host; \
             oversized tool results stay in the conversation"
        );
        Ok(storage)
    }

    /// Whether every child policy denies reading the session-store namespace: the sandbox is
    /// enforcing, the namespace is not among the paths a command can still read, and the
    /// rustain credential store is itself protected (the namespace rides in that same set).
    #[cfg(feature = "tool-output-offload")]
    pub(crate) fn denies_session_store_reads(&self, namespace: &Path) -> bool {
        match &self.session.status {
            SandboxStatus::Enforced {
                unprotected,
                credentials_unprotected,
                ..
            } => {
                !*credentials_unprotected
                    && !unprotected
                        .iter()
                        .any(|p| p.starts_with(namespace) || namespace.starts_with(p))
            }
            _ => false,
        }
    }

    /// Enable the store only behind a verified enforcing binding that also denies tool
    /// commands read access to the session-store namespace; otherwise refuse visibly.
    #[cfg(feature = "tool-output-offload")]
    fn enable_tool_output_offload(
        &self,
        storage: crate::adapters::filesystem::FileSystemStorage,
        address: &crate::infrastructure::session_store::SessionStoreAddress,
    ) -> anyhow::Result<crate::adapters::filesystem::FileSystemStorage> {
        anyhow::ensure!(
            storage.sessions_dir() == address.sessions(),
            "tool-output offload requires the validated session store directory"
        );
        let namespace = address.data_root().join("session-stores");
        if !self.denies_session_store_reads(&namespace) {
            tracing::warn!(
                target: "rustain::sandbox",
                "tool-output offload is unavailable: tool commands could read the session store; \
                 oversized tool results stay in the conversation"
            );
            return Ok(storage);
        }
        storage.with_tool_output_offload_unverified(
            self.tool_output_threshold
                .unwrap_or(crate::domain::models::tool_output::OFFLOAD_THRESHOLD_DEFAULT_BYTES),
        )
    }

    pub(crate) fn verify_session_store(
        &self,
        address: &crate::infrastructure::session_store::SessionStoreAddress,
        actual_workspace: &Path,
    ) -> anyhow::Result<()> {
        let roots = &self.session.scope.writable_roots;
        address.validate_binding(actual_workspace, roots)?;
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        {
            use std::os::fd::AsRawFd as _;
            use std::os::unix::fs::MetadataExt as _;

            let mut checked = 0;
            self.manager.check_held_writable_roots(&mut |label, fd| {
                let via_fd = PathBuf::from("/proc/self/fd").join(fd.as_raw_fd().to_string());
                let opened = std::fs::metadata(&via_fd)?;
                let by_name = std::fs::metadata(label)?;
                if opened.dev() != by_name.dev() || opened.ino() != by_name.ino() {
                    return Err(std::io::Error::other(
                        "a held sandbox writable root has changed since resolution",
                    ));
                }
                let current = std::fs::read_link(via_fd)?;
                if current != label || !roots.iter().any(|root| root == label) {
                    return Err(std::io::Error::other(
                        "a held sandbox writable root cannot be matched to its validated path",
                    ));
                }
                checked += 1;
                Ok(())
            })?;
            anyhow::ensure!(
                checked == roots.len()
                    || !matches!(self.session.status, SandboxStatus::Enforced { .. }),
                "not all sandbox writable roots had a checked descriptor"
            );
        }
        Ok(())
    }
}

/// True when `root` and `protected` are the same directory or one lies inside
/// the other by **inode**, however each is named: a bind mount or symlink of
/// the source tree elsewhere compares equal here though the pathnames are
/// disjoint. The filesystem root is never matched on its own.
fn aliases_by_identity(root: &Path, protected: &Path) -> bool {
    let inside = |inner: &Path, outer: &Path| {
        outer.parent().is_some()
            && inode_of(outer).is_some_and(|id| {
                inner
                    .ancestors()
                    .filter(|ancestor| ancestor.parent().is_some())
                    .any(|ancestor| inode_of(ancestor) == Some(id))
            })
    };
    inside(root, protected) || inside(protected, root)
}

/// The device files a worktree child may keep writing to (what a shell
/// redirect or a build tool opens), by explicit path.
const CHILD_DEVICE_FILES: [&str; 5] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
];

/// `root` is exactly one of [`CHILD_DEVICE_FILES`] and is a character device
/// (not a symlink, not a regular file that happens to be named like one).
fn is_verified_device(root: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        CHILD_DEVICE_FILES
            .iter()
            .any(|device| Path::new(device) == root)
            && std::fs::symlink_metadata(root).is_ok_and(|meta| meta.file_type().is_char_device())
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        false
    }
}

/// Story 23.7 (AC2): the write set of one worktree child: its own `checkout`
/// plus the verified device files from [`CHILD_DEVICE_FILES`] among the
/// session's roots. Every other ancillary root (temporary directories,
/// toolchain caches, configured directories **and** configured regular files,
/// which may be hard links to protected inodes) is dropped:
/// a directory grant can alias the source tree through a bind mount of a
/// subdirectory, or hold the source's separate Git directory, and Landlock
/// grants are a union that cannot be carved back. The cost (no shared temp or
/// cache writes for a worktree child) is an owner decision to revisit with
/// verified mount coordinates.
pub(crate) fn child_writable_roots(
    session_roots: &[PathBuf],
    checkout: &Path,
    protected: &[PathBuf],
) -> Vec<PathBuf> {
    let mut roots = vec![checkout.to_path_buf()];
    for root in session_roots {
        let is_file = is_verified_device(root);
        let overlaps = protected.iter().any(|path| {
            root.starts_with(path) || path.starts_with(root) || aliases_by_identity(root, path)
        });
        if is_file && !overlaps && !roots.contains(root) {
            roots.push(root.clone());
        }
    }
    roots
}

impl ResolvedSandbox {
    /// Story 23.7 (AC2): a sandbox for one worktree child, built after its
    /// checkout exists and before any tool or process of it starts. Refuses
    /// unless the session sandbox enforces (a worktree child never runs
    /// unconfined, YOLO included) and the backend can hold a distinct write
    /// set. The child's policy is a **ceiling** (its write set from
    /// [`child_writable_roots`], the session's network setting); what it may do
    /// at each dispatch is that ceiling narrowed by the live session policy the
    /// tool adapter passes in.
    pub(crate) fn for_child_checkout(
        &self,
        checkout: &Path,
        protected: &[PathBuf],
    ) -> Result<ResolvedSandbox, SandboxResolveError> {
        let failed = |reason: String| SandboxResolveError::WorkspaceAuthority { reason };
        if self.session.scope.off || !matches!(self.session.status, SandboxStatus::Enforced { .. })
        {
            return Err(failed(
                "a worktree child requires an enforcing sandbox; none is active".to_string(),
            ));
        }
        let checkout = std::fs::canonicalize(checkout).map_err(|e| failed(e.to_string()))?;
        let protected: Vec<PathBuf> = protected.iter().map(|p| canonical_or_lexical(p)).collect();
        let roots = child_writable_roots(&self.session.scope.writable_roots, &checkout, &protected);
        admit_write_capability(&roots).map_err(|e| failed(e.to_string()))?;
        let inner = self
            .manager
            .for_child(&roots, Some(&checkout))
            .map_err(|e| failed(e.to_string()))?;
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: roots.clone(),
            read_only_paths: Vec::new(),
            network: self.session.scope.network,
        };
        let manager: Arc<dyn SandboxManager> = Arc::new(TrackedChildSandbox {
            inner,
            ceiling: policy.clone(),
        });
        let scope = SandboxScope {
            writable_roots: roots,
            network: self.session.scope.network,
            off: false,
        };
        Ok(ResolvedSandbox {
            manager,
            policy,
            session: SandboxSession {
                scope,
                ..self.session.clone()
            },
            tool_output_threshold: self.tool_output_threshold,
        })
    }
}

/// Story 23.7 (AC2): the child's own held write set, narrowed at **every**
/// dispatch by the live session policy. The child's descriptors are its private
/// ceiling; the session cell stays the authority for "what may run now", so a
/// switch to Plan/read-only (or network off) reaches an already running child's
/// next command instead of being overwritten by a snapshot taken at launch.
struct TrackedChildSandbox {
    inner: Arc<dyn SandboxManager>,
    /// Write set and network the child may ever use.
    ceiling: SandboxPolicy,
}

/// `child` intersected with `live`; `None` when `child` is permissive (a
/// worktree child never is).
fn narrowed_to_live(child: &SandboxPolicy, live: &SandboxPolicy) -> Option<SandboxPolicy> {
    let live_network = match live {
        SandboxPolicy::Permissive => true,
        SandboxPolicy::ReadOnly { network } | SandboxPolicy::WorkspaceWrite { network, .. } => {
            *network
        }
    };
    let live_writes = matches!(
        live,
        SandboxPolicy::Permissive | SandboxPolicy::WorkspaceWrite { .. }
    );
    match child {
        SandboxPolicy::Permissive => None,
        SandboxPolicy::ReadOnly { network } => Some(SandboxPolicy::ReadOnly {
            network: *network && live_network,
        }),
        SandboxPolicy::WorkspaceWrite {
            writable_roots,
            read_only_paths,
            network,
        } if live_writes => Some(SandboxPolicy::WorkspaceWrite {
            writable_roots: writable_roots.clone(),
            read_only_paths: read_only_paths.clone(),
            network: *network && live_network,
        }),
        SandboxPolicy::WorkspaceWrite { network, .. } => Some(SandboxPolicy::ReadOnly {
            network: *network && live_network,
        }),
    }
}

#[async_trait::async_trait]
impl SandboxManager for TrackedChildSandbox {
    fn kind(&self) -> crate::domain::models::sandbox::SandboxAdapterKind {
        self.inner.kind()
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn workspace_binding(&self) -> Option<&dyn crate::domain::ports::WorkspaceAuthority> {
        self.inner.workspace_binding()
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn check_held_writable_roots(
        &self,
        check: &mut dyn FnMut(&Path, std::os::fd::BorrowedFd<'_>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.inner.check_held_writable_roots(check)
    }

    async fn apply(
        &self,
        cmd: &mut tokio::process::Command,
        policy: &SandboxPolicy,
    ) -> Result<(), crate::domain::models::sandbox::SandboxError> {
        // `policy` is the live session policy: the child's tool adapter shares the
        // session cell, so it is current at this very dispatch.
        let effective = narrowed_to_live(&self.ceiling, policy).ok_or_else(|| {
            crate::domain::models::sandbox::SandboxError::Unsupported {
                adapter: self.inner.kind(),
                reason: "a worktree child cannot run under a permissive policy".to_string(),
            }
        })?;
        self.inner.apply(cmd, &effective).await
    }
}

/// A `[sandbox]` setting no session can start with.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SandboxResolveError {
    #[error(
        "[sandbox].adapter = \"landlock\" requires Landlock, but {reason}. Use a Linux kernel \
         with Landlock ABI 3 or later (6.2+), or set [sandbox].adapter = \"auto\" or \"noop\"."
    )]
    LandlockRequired { reason: String },
    #[error("{0}")]
    InvalidAdapter(String),
    #[error("cannot authorize workspace file operations: {reason}")]
    WorkspaceAuthority { reason: String },
    #[error(
        "a write-capable session here could write the per-user hook registration location \
         (its writable roots contain your configuration directory). Run from a project \
         directory that does not contain it, or narrow [sandbox].writable_roots."
    )]
    HookRegistrationExposed,
    #[error(
        "a write-capable session here could write the paired conversation's private directory \
         (`conversation` under your data directory, which holds the sender record and the \
         session scopes). Run from a project directory that does not reach it, narrow \
         [sandbox].writable_roots, or move RUSTAIN_DATA_DIR out of the writable roots."
    )]
    ConversationNamespaceExposed,
}

/// The one place hooks can be registered (Story 23.2a), when the platform has one.
fn hook_registration_path() -> Option<PathBuf> {
    dirs::config_dir().map(|base| base.join("rustain").join("hooks.toml"))
}

/// Whether any of `roots` can reach the hook registration location `path`: the one shared
/// physical-path exposure walk ([`config_exposed`]) judges the path by every lexical entry, every
/// directory and link the walk stands in or resolves through, the final (possibly absent)
/// object, (device, inode) and mount aliases. There is no hooks-specific path logic.
pub(crate) fn registration_exposed(path: &Path, roots: &[PathBuf]) -> bool {
    config_exposed(path, roots)
}

/// Whether tool commands of a write-capable session could write `path`, or any directory on
/// the way to it, or put something inside it: the same physical-path walk as
/// [`registration_exposed`], over the writable set this session would have. A sandbox
/// configured off has no writable set and confines nothing, so it answers `false`.
pub(crate) fn tool_writable(
    config: &crate::domain::models::SandboxConfig,
    workspace: &Path,
    host: &HostPaths,
    path: &Path,
) -> bool {
    if config.adapter == "noop" {
        return false;
    }
    let (roots, _) = writable_set(config, workspace, host);
    roots_reach(path, &roots)
}

/// Whether any of `roots` is, holds, or lies inside `protected`, judged both ways by the one
/// physical walk ([`config_exposed`]): a root that is `protected` or one of its ancestors
/// exposes it, and a root inside it is found by asking whether that root is exposed by
/// `protected` taken as the writable root. Names, links and mount aliases do not matter.
fn roots_reach(protected: &Path, roots: &[PathBuf]) -> bool {
    let as_root = [protected.to_path_buf()];
    config_exposed(protected, roots)
        || roots.iter().any(|root| {
            // A file root is judged by the directory that holds it: the walk distrusts any
            // file with a second name, which says nothing about lying inside `protected`.
            let root = canonical_or_lexical(root);
            let holder = if root.is_dir() {
                Some(root.as_path())
            } else {
                root.parent()
            };
            holder.is_some_and(|dir| config_exposed(dir, &as_root))
        })
}

/// The paired conversation's private directory, while it exists.
fn existing_conversation_root() -> Option<PathBuf> {
    crate::infrastructure::paths::conversation_root()
        .ok()
        .filter(|root| std::fs::symlink_metadata(root).is_ok())
}

/// The conversation half of [`admit_write_capability`], asked again at every confined launch:
/// the directory may appear after this session was admitted, when another daemon on the same
/// data directory turns conversation on. From then on this session launches no writer that
/// reaches it.
pub(crate) fn admit_launch(
    policy: &SandboxPolicy,
) -> Result<(), crate::domain::models::sandbox::SandboxError> {
    if let SandboxPolicy::WorkspaceWrite { writable_roots, .. } = policy
        && let Some(root) = existing_conversation_root()
        && roots_reach(&root, writable_roots)
    {
        return Err(
            crate::domain::models::sandbox::SandboxError::RulesetBuildFailed(
                SandboxResolveError::ConversationNamespaceExposed.to_string(),
            ),
        );
    }
    Ok(())
}

/// Story 23.2a: THE admission of write capability. A session whose tool commands can write the
/// hook registration location (the file or any directory above it) could plant a hook that a
/// later, unrelated session would trust, even while no hook exists yet. Every point that creates
/// or widens write capability calls this with the roots it grants: session start
/// ([`resolve_sandbox`], whatever the initial mode, so a later Plan to Normal/AutoEdit switch, a
/// plan approval and the stdio-MCP workspace-write ceiling all derive from an admitted scope), a
/// permission-mode change that re-derives the write policy ([`apply_permission_mode`]), and a
/// child checkout's write set (`for_child_checkout`, which serves subagent, task, cron and A2A
/// children). Two locations are protected: the hook registration location, and the paired
/// conversation's private directory, which a tool child could use to redirect a workspace's
/// scope or erase a sender record. The latter counts only while it exists, so an operator who
/// never enabled conversation or local sessions sees no change; a root reaches it by being it,
/// holding it, or lying inside it ([`roots_reach`]). A session admitted before it existed is
/// judged again at each launch ([`admit_launch`]).
pub(crate) fn admit_write_capability(roots: &[PathBuf]) -> Result<(), SandboxResolveError> {
    admit_write_capability_for(
        hook_registration_path().as_deref(),
        existing_conversation_root().as_deref(),
        roots,
    )
}

fn admit_write_capability_for(
    registration: Option<&Path>,
    conversation: Option<&Path>,
    roots: &[PathBuf],
) -> Result<(), SandboxResolveError> {
    if registration.is_some_and(|path| registration_exposed(path, roots)) {
        return Err(SandboxResolveError::HookRegistrationExposed);
    }
    if conversation.is_some_and(|path| roots_reach(path, roots)) {
        return Err(SandboxResolveError::ConversationNamespaceExposed);
    }
    Ok(())
}

/// Resolve `[sandbox]` for `workspace` and `mode` against the probed host
/// (ADR-23-1-01 §6). `"noop"` → off; `"auto"` → Landlock when available,
/// else unconfined with status `Unavailable`/`NotSupported`; `"landlock"` →
/// Landlock or [`SandboxResolveError::LandlockRequired`].
pub fn resolve_sandbox(
    app_config: &AppConfig,
    workspace: &Path,
    mode: PermissionMode,
    probe: &SandboxProbe,
) -> Result<ResolvedSandbox, SandboxResolveError> {
    let config = &app_config.sandbox;
    let host = &probe.host;
    let configured_roots: Vec<PathBuf> = config
        .writable_roots
        .iter()
        .map(|p| expand(p, workspace, host.home.as_deref()))
        .collect();
    let session = |scope: SandboxScope, status: SandboxStatus| SandboxSession {
        scope,
        status,
        adapter: config.adapter.clone(),
        configured_roots: configured_roots.clone(),
        provenance: config.provenance.clone(),
    };
    let required = match config.adapter.as_str() {
        "noop" => {
            return Ok(ResolvedSandbox {
                session: session(SandboxScope::off(), SandboxStatus::Off),
                tool_output_threshold: app_config.tool_output.offload_threshold_bytes,
                ..ResolvedSandbox::off()
            });
        }
        "auto" => false,
        "landlock" => true,
        other => {
            return Err(SandboxResolveError::InvalidAdapter(
                crate::infrastructure::startup::validate_sandbox_adapter(other)
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| format!("unknown sandbox adapter `{other}`")),
            ));
        }
    };
    let (writable_roots, missing_roots) = writable_set(config, workspace, host);
    let scope = SandboxScope {
        writable_roots,
        network: config.network,
        off: false,
    };

    if !scope.off {
        admit_write_capability(&scope.writable_roots)?;
    }

    let unavailable =
        |reason: String| -> Result<(Arc<dyn SandboxManager>, SandboxStatus), SandboxResolveError> {
            if required {
                Err(SandboxResolveError::LandlockRequired { reason })
            } else {
                Ok((
                    Arc::new(NoOpSandbox) as Arc<dyn SandboxManager>,
                    SandboxStatus::Unavailable { reason },
                ))
            }
        };
    let macos_refused = |reason: String| {
        (
            Arc::new(MacosRefusal::new(reason.clone())) as Arc<dyn SandboxManager>,
            SandboxStatus::MacosRefused { reason },
        )
    };
    let (manager, status) = match &probe.landlock {
        LandlockProbe::Available { abi } => {
            let (protected, unprotected, credentials_unprotected) =
                deny_set(config, workspace, host, &scope.writable_roots);
            match landlock_manager(
                *abi,
                protected,
                &scope.writable_roots,
                workspace,
                probe.inject_not_enforced,
            )? {
                Some(Ok(manager)) => (
                    manager,
                    SandboxStatus::Enforced {
                        abi: *abi,
                        network_enforced: config.network || *abi >= 4,
                        unprotected,
                        missing_roots,
                        ipc_scoped: *abi >= 6,
                        broad_roots: broad_roots(&scope.writable_roots, host.home.as_deref()),
                        credentials_unprotected,
                        exposed_config: exposed_config(
                            &config.provenance.trusted_files,
                            &scope.writable_roots,
                        ),
                    },
                ),
                Some(Err(reason)) => unavailable(reason)?,
                None => unavailable(NOT_BUILT.to_string())?,
            }
        }
        LandlockProbe::Unavailable { reason } => unavailable(reason.clone())?,
        LandlockProbe::NotSupported { os } => {
            if required {
                return Err(SandboxResolveError::LandlockRequired {
                    reason: format!("Landlock does not exist on {os}"),
                });
            }
            match &probe.macos {
                MacosProbe::NotSupported => (
                    Arc::new(NoOpSandbox) as Arc<dyn SandboxManager>,
                    SandboxStatus::NotSupported { os: os.clone() },
                ),
                MacosProbe::Unavailable { reason } => {
                    macos_refused(format!("no sandbox mechanism is available: {reason}"))
                }
                MacosProbe::SelfCheckFailed { reason } => {
                    macos_refused(format!("the sandbox self-check failed: {reason}"))
                }
                MacosProbe::Available { mechanism, applier } => {
                    // The profile subtracts, so it carries the complete deny set,
                    // never the list Landlock needs filtered (Story 23.16 AC1).
                    match full_deny_set(config, workspace, host).and_then(|deny| {
                        // Every policy derived from this scope has these paths and
                        // roots: a bound that cannot be translated refuses now.
                        translate(&scope.ceiling(), &deny)
                            .map(|_| deny)
                            .map_err(|e| e.to_string())
                    }) {
                        Err(error) => {
                            macos_refused(format!("the sandbox profile cannot be built: {error}"))
                        }
                        Ok(deny) => (
                            Arc::new(MacosSandbox::new(Arc::clone(applier), deny))
                                as Arc<dyn SandboxManager>,
                            SandboxStatus::MacosEnforced {
                                mechanism: mechanism.clone(),
                                missing_roots,
                                broad_roots: broad_roots(
                                    &scope.writable_roots,
                                    host.home.as_deref(),
                                ),
                                exposed_config: exposed_config(
                                    &config.provenance.trusted_files,
                                    &scope.writable_roots,
                                ),
                            },
                        ),
                    }
                }
            }
        }
    };
    let policy = SandboxPolicy::from_mode(mode, &scope);
    Ok(ResolvedSandbox {
        manager,
        policy,
        session: session(scope, status),
        tool_output_threshold: app_config.tool_output.offload_threshold_bytes,
    })
}

/// Whether `other` is, by filesystem object identity (device and inode, so a
/// bind mount or an alternative spelling counts), the credential subtree `root`
/// or one of its ancestors, or sits inside `root` through such an alias.
pub(crate) fn shares_object(root: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let root_chain: Vec<(u64, u64)> = root.ancestors().filter_map(id).collect();
    if id(other).is_some_and(|object| root_chain.contains(&object)) {
        return true;
    }
    match id(root) {
        Some(object) => other.ancestors().filter_map(id).any(|o| o == object),
        None => false,
    }
}

/// What the sandbox the sessions use says about `root` (a credential subtree):
/// `(enforced, denied, writable roots)`. `denied` means the subtree is in the
/// deny set and not readable through any writable root. `None` when the
/// sandbox cannot be resolved (nothing is then proved).
pub fn subtree_facts(
    app_config: &AppConfig,
    workspace: &Path,
    probe: &SandboxProbe,
    root: &Path,
) -> Option<(bool, bool, Vec<PathBuf>)> {
    let resolved = resolve_sandbox(app_config, workspace, PermissionMode::Normal, probe).ok()?;
    let root = canonical_or_lexical(root);
    let (enforced, denied) = match &resolved.session.status {
        SandboxStatus::Enforced {
            unprotected,
            credentials_unprotected,
            ..
        } => (
            true,
            !credentials_unprotected
                && !unprotected
                    .iter()
                    .any(|path| path.starts_with(&root) || root.starts_with(path))
                && !resolved.session.scope.writable_roots.iter().any(|w| {
                    w.starts_with(&root) || root.starts_with(w) || shares_object(&root, w)
                }),
        ),
        _ => (false, false),
    };
    Some((
        enforced,
        denied,
        resolved.session.scope.writable_roots.clone(),
    ))
}

/// The Landlock manager, holding a descriptor of every writable root opened
/// now (`O_PATH|O_NOFOLLOW`): later spawns reuse these inodes, so a confined
/// command that swaps a root for a symlink widens nothing (review H2).
#[cfg(all(target_os = "linux", feature = "sandbox"))]
fn landlock_manager(
    abi: u32,
    deny_read: Vec<PathBuf>,
    writable_roots: &[PathBuf],
    workspace: &Path,
    inject_not_enforced: bool,
) -> Result<Option<Result<Arc<dyn SandboxManager>, String>>, SandboxResolveError> {
    let sandbox =
        match crate::adapters::sandbox::LandlockSandbox::new(abi, deny_read, writable_roots) {
            Ok(sandbox) => sandbox,
            Err(error) => return Ok(Some(Err(error.to_string()))),
        };
    let failed = |reason| SandboxResolveError::WorkspaceAuthority { reason };
    let path = std::fs::canonicalize(workspace).map_err(|error| failed(error.to_string()))?;
    let sandbox = sandbox
        .bind_workspace(path)
        .map_err(|error| failed(error.to_string()))?;
    Ok(Some(Ok(Arc::new(
        sandbox.with_injected_not_enforced(inject_not_enforced),
    ))))
}

#[cfg(not(all(target_os = "linux", feature = "sandbox")))]
fn landlock_manager(
    _abi: u32,
    _deny_read: Vec<PathBuf>,
    _writable_roots: &[PathBuf],
    _workspace: &Path,
    _inject_not_enforced: bool,
) -> Result<Option<Result<Arc<dyn SandboxManager>, String>>, SandboxResolveError> {
    Ok(None)
}

/// `~/x` against home, a relative path against the workspace.
fn expand(path: &Path, workspace: &Path, home: Option<&Path>) -> PathBuf {
    if let (Ok(rest), Some(home)) = (path.strip_prefix("~"), home) {
        return home.join(rest);
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}
/// Roots that can expose configuration, including proposed roots. These are
/// calculated before any candidate file is allowed to set the adapter.
pub(crate) fn exposure_roots(
    workspace: &Path,
    host: &HostPaths,
    proposed: impl IntoIterator<Item = PathBuf>,
) -> Vec<PathBuf> {
    std::iter::once(workspace.to_path_buf())
        .chain(host.temp_dirs.iter().cloned())
        .chain(host.device_files.iter().cloned())
        .chain(host.cache_dirs.iter().cloned())
        .chain(
            proposed
                .into_iter()
                .map(|p| expand(&p, workspace, host.home.as_deref())),
        )
        .map(|p| exposure_path(&p))
        .collect()
}

/// Whether the regular file at `path`, as seen through an opened descriptor, has exactly
/// one name. Unopenable counts as not single (exposed).
#[cfg(unix)]
fn single_link(path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .and_then(|file| file.metadata())
        .is_ok_and(|meta| meta.nlink() == 1)
}

#[cfg(not(unix))]
fn single_link(_path: &Path) -> bool {
    true
}

/// Most symlinks one resolution follows (the kernel's own limit); more, or a loop, is exposed.
const MAX_LINK_HOPS: usize = 40;

/// Whether a config source is exposed to the agent.
///
/// The path is resolved PHYSICALLY, the classic `realpath` walk: a component queue starts
/// at `/` (the working directory first, for a relative path); `.` is skipped; `..` moves
/// to the physical parent of the directory the walk stands in (that directory is already
/// link-free, so popping is correct); a symlink is read and its target components are
/// pushed IN FRONT of the remaining queue (an absolute target restarts at `/`).
///
/// The decision is made on what the walk visits: every physical directory it stands in
/// (so the directory containing each link and the one containing the final file) must
/// not be exposed, which also means no link of the chain can be replaced by the agent;
/// the final object gets the same by-path / inode / mount-alias check. A component that
/// cannot be inspected, a loop, or more than [`MAX_LINK_HOPS`] links is exposed. Only a
/// genuinely missing component ends the walk as "absent" (the directories before it are
/// still checked: the agent could create it there).
pub(crate) fn config_exposed(path: &Path, roots: &[PathBuf]) -> bool {
    use std::ffi::OsString;
    use std::path::Component;

    let roots: Vec<PathBuf> = roots.iter().map(|root| exposure_path(root)).collect();
    let root_inodes: Vec<Option<(u64, u64)>> = roots.iter().map(|root| inode_of(root)).collect();
    #[cfg(target_os = "linux")]
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok();
    let object_exposed = |object: &Path| -> bool {
        if object == Path::new("/") {
            return false;
        }
        let inode = inode_of(object);
        let by_path = roots.iter().zip(&root_inodes).any(|(root, root_inode)| {
            object.starts_with(root) || root_inode.is_some() && inode == *root_inode
        });
        #[cfg(target_os = "linux")]
        let aliased = mountinfo
            .as_deref()
            .is_none_or(|table| alias_in_mountinfo(table, &exposure_path(object), &roots));
        #[cfg(not(target_os = "linux"))]
        let aliased = false;
        by_path || aliased
    };

    let split = |path: &Path| -> Vec<OsString> {
        path.components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_owned()),
                Component::ParentDir => Some("..".into()),
                Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
            })
            .collect()
    };
    let mut queue: std::collections::VecDeque<OsString> = std::collections::VecDeque::new();
    if !path.is_absolute() {
        let Ok(cwd) = std::env::current_dir() else {
            return true;
        };
        queue.extend(split(&cwd));
    }
    queue.extend(split(path));
    let mut current = PathBuf::from("/");
    let mut links = 0usize;
    while let Some(component) = queue.pop_front() {
        if component == ".." {
            current.pop();
            if object_exposed(&current) {
                return true;
            }
            continue;
        }
        let next = current.join(&component);
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(meta) => meta,
            // Genuinely absent: the agent could create it where the walk stands, which
            // the directories checked so far already cover.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Where the missing remainder would be created (nothing below exists, so
                // `..` is lexical from here on) must not lie under a writable root either.
                let mut absent = next;
                for part in queue {
                    if part == ".." {
                        absent.pop();
                    } else {
                        absent.push(part);
                    }
                }
                return object_exposed(&absent);
            }
            Err(_) => return true,
        };
        let kind = meta.file_type();
        if kind.is_symlink() {
            links += 1;
            // A link directly in `/` is not something an operator config should rely on.
            if links > MAX_LINK_HOPS || current == Path::new("/") {
                return true;
            }
            let Ok(target) = std::fs::read_link(&next) else {
                return true;
            };
            if target.is_absolute() {
                current = PathBuf::from("/");
            }
            for part in split(&target).into_iter().rev() {
                queue.push_front(part);
            }
        } else if kind.is_dir() {
            current = next;
            if object_exposed(&current) {
                return true;
            }
        } else {
            // A file ends the walk; components after it cannot resolve. A second name
            // (hard link) for the same inode, possibly inside a writable root, would let
            // the agent edit it in place, so the OPENED file must have exactly one link.
            return !queue.is_empty()
                || current == Path::new("/")
                || object_exposed(&next)
                || kind.is_file() && !single_link(&next);
        }
    }
    false
}

/// A bind mount can show an operator directory under a writable root through a path
/// that shares no prefix with it. On Linux the mount table decides: the file is exposed
/// when a mount of the SAME device whose mount point lies at or under a writable root
/// also backs the file's path within that device. If the table cannot be read the file
/// is treated as exposed (fail closed). Other platforms have no such check yet (WPB-10).
#[cfg(target_os = "linux")]
fn mount_alias_exposed(path: &Path, roots: &[PathBuf]) -> bool {
    let Ok(table) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return true;
    };
    let roots: Vec<PathBuf> = roots.iter().map(|root| exposure_path(root)).collect();
    alias_in_mountinfo(&table, &exposure_path(path), &roots)
}

#[cfg(not(target_os = "linux"))]
fn mount_alias_exposed(_path: &Path, _roots: &[PathBuf]) -> bool {
    false
}

/// The pure part of [`mount_alias_exposed`], over `mountinfo` text and canonical paths.
///
/// A path can be reached by several pathnames (bind mounts). `path` is first located
/// within its device (`root` + remainder, mountinfo fields 4 and 5); then:
/// 1. every mount of that device that exposes the location translates it to a pathname
///    (`point` + remainder), and the file is exposed if one lies below a writable root
///    (a root above the mount point, at it, or INSIDE the mounted tree);
/// 2. every writable root is located within its own device the same way, and the file
///    is exposed if its device location lies below one (a root under a different
///    pathname than the file's).
///
/// A table that cannot be parsed, or no mount holding `path`, counts as exposed.
fn alias_in_mountinfo(table: &str, path: &Path, roots: &[PathBuf]) -> bool {
    struct Mount {
        device: String,
        root: PathBuf,
        point: PathBuf,
    }
    // `\040`-style octal escapes keep spaces out of the whitespace-separated fields.
    let unescape = |field: &str| {
        let mut out = String::new();
        let mut chars = field.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                let digits: String = (0..3)
                    .filter_map(|_| chars.next_if(char::is_ascii_digit))
                    .collect();
                if let Ok(code) = u8::from_str_radix(&digits, 8) {
                    out.push(code as char);
                    continue;
                }
                out.push_str(&digits);
            } else {
                out.push(c);
            }
        }
        PathBuf::from(out)
    };
    let mut mounts = Vec::new();
    for line in table.lines().filter(|line| !line.trim().is_empty()) {
        let mut fields = line.split_whitespace();
        let (Some(device), Some(root), Some(point)) = (fields.nth(2), fields.next(), fields.next())
        else {
            return true;
        };
        mounts.push(Mount {
            device: device.to_owned(),
            root: unescape(root),
            point: unescape(point),
        });
    }
    // The mount that holds `of` (the longest mount point above it) and its location
    // within that mount's device.
    let locate = |of: &Path| {
        mounts
            .iter()
            .filter(|mount| of.starts_with(&mount.point))
            .max_by_key(|mount| mount.point.components().count())
            .map(|mount| {
                let rest = of
                    .strip_prefix(&mount.point)
                    .unwrap_or_else(|_| Path::new(""));
                (mount.device.clone(), mount.root.join(rest))
            })
    };
    let Some((device, within)) = locate(path) else {
        return true;
    };
    // 1. Every pathname this location has, below a writable root?
    for mount in mounts.iter().filter(|mount| mount.device == device) {
        if let Ok(rest) = within.strip_prefix(&mount.root) {
            let translated = mount.point.join(rest);
            if roots.iter().any(|root| translated.starts_with(root)) {
                return true;
            }
        }
    }
    // 2. Every writable root's own location in this device, above the file's?
    roots.iter().any(|root| {
        locate(root).is_some_and(|(root_device, root_within)| {
            root_device == device && within.starts_with(&root_within)
        })
    })
}

/// `W` (ADR-23-1-01 §4): canonical existing roots, and the missing ones.
fn writable_set(
    config: &crate::domain::models::SandboxConfig,
    workspace: &Path,
    host: &HostPaths,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let candidates = std::iter::once(workspace.to_path_buf())
        .chain(host.temp_dirs.iter().cloned())
        .chain(host.device_files.iter().cloned())
        .chain(host.cache_dirs.iter().cloned())
        .chain(
            config
                .writable_roots
                .iter()
                .map(|p| expand(p, workspace, host.home.as_deref())),
        );
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut missing = Vec::new();
    for candidate in candidates {
        match std::fs::canonicalize(&candidate) {
            Ok(root) => {
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
            Err(_) => missing.push(candidate),
        }
    }
    (roots, missing)
}

/// A path with its deepest existing ancestor canonicalized and the missing
/// suffix re-appended, so a not-yet-existing path below a symlinked directory
/// is spelled by its physical location (a profile matches physical paths).
/// `Err` when the ancestor's identity cannot be established.
fn physical_path(path: &Path) -> Result<PathBuf, String> {
    let mut ancestor = path;
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(mut resolved) => {
                for name in missing.iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match (ancestor.parent(), ancestor.file_name()) {
                    (Some(parent), Some(name)) if parent != ancestor => {
                        missing.push(name);
                        ancestor = parent;
                    }
                    _ => return Err(format!("{} has no existing ancestor", path.display())),
                }
            }
            Err(error) => {
                return Err(format!("cannot resolve {}: {error}", ancestor.display()));
            }
        }
    }
}

/// Every path the deny set considers before any filtering, in physical form:
/// `HostPaths::credential_files` (the credential store and its temporary, the
/// session-store namespace, the MCP OAuth subtree) then `[sandbox].deny_read`.
fn deny_candidates(
    config: &crate::domain::models::SandboxConfig,
    workspace: &Path,
    host: &HostPaths,
) -> Result<Vec<PathBuf>, String> {
    let credentials = host.credential_files.iter().cloned();
    let private = host.private_dirs.iter().cloned();
    let configured = config
        .deny_read
        .iter()
        .map(|p| expand(p, workspace, host.home.as_deref()));
    credentials
        .chain(private)
        .chain(configured)
        .map(|path| physical_path(&path))
        .collect()
}

/// The complete deny set for a macOS profile, which can subtract a path that
/// lies inside a writable root: [`deny_candidates`] without duplicates.
fn full_deny_set(
    config: &crate::domain::models::SandboxConfig,
    workspace: &Path,
    host: &HostPaths,
) -> Result<Vec<PathBuf>, String> {
    let mut all: Vec<PathBuf> = Vec::new();
    for path in deny_candidates(config, workspace, host)? {
        if !all.contains(&path) {
            all.push(path);
        }
    }
    Ok(all)
}

/// The deny set, canonical: (protected, unprotected, credentials exposed). A
/// denied path under a writable root cannot be carved out (Landlock grants are
/// a union), and a writable root inside a denied directory stays readable;
/// both are reported as unprotected while the rest of the directory stays
/// denied.
fn deny_set(
    config: &crate::domain::models::SandboxConfig,
    workspace: &Path,
    host: &HostPaths,
    writable_roots: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>, bool) {
    let mut protected: Vec<PathBuf> = Vec::new();
    let mut unprotected: Vec<PathBuf> = Vec::new();
    let mut credentials_exposed = false;
    let credentials = host.credential_files.iter().map(|p| (p.clone(), true));
    let private = host.private_dirs.iter().map(|p| (p.clone(), false));
    let configured = config
        .deny_read
        .iter()
        .map(|p| (expand(p, workspace, host.home.as_deref()), false));
    for (path, credential) in credentials.chain(private).chain(configured) {
        let path = canonical_or_lexical(&path);
        if writable_roots.iter().any(|root| path.starts_with(root)) {
            credentials_exposed |= credential;
            if !unprotected.contains(&path) {
                unprotected.push(path);
            }
            continue;
        }
        for root in writable_roots {
            if root.starts_with(&path) && !unprotected.contains(root) {
                unprotected.push(root.clone());
            }
        }
        if !protected.contains(&path) {
            protected.push(path);
        }
    }
    (protected, unprotected, credentials_exposed)
}

/// Writable roots that bound nothing: `/`, the home directory or an ancestor
/// of it (Story 23.1 review M3).
fn broad_roots(writable_roots: &[PathBuf], home: Option<&Path>) -> Vec<PathBuf> {
    let home = home.map(canonical_or_lexical);
    // Security review R2-L1: compare inodes too, so home (or an ancestor)
    // reached through a bind mount or second mount is caught.
    let home_inodes: Vec<(u64, u64)> = home
        .iter()
        .flat_map(|h| h.ancestors())
        .filter_map(inode_of)
        .collect();
    writable_roots
        .iter()
        .filter(|root| {
            root.as_path() == Path::new("/")
                || home.as_ref().is_some_and(|h| h.starts_with(root))
                || inode_of(root).is_some_and(|id| home_inodes.contains(&id))
        })
        .cloned()
        .collect()
}

/// `(st_dev, st_ino)` of an existing path.
fn inode_of(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Security review R2-M2: trusted configuration files a tool command could
/// write, the file or the directory holding it lying in a writable root.
fn exposed_config(trusted_files: &[PathBuf], writable_roots: &[PathBuf]) -> Vec<PathBuf> {
    trusted_files
        .iter()
        .filter(|file| config_exposed(file, writable_roots))
        .cloned()
        .collect()
}

/// Canonicalize the deepest existing ancestor, retaining missing components.
fn exposure_path(path: &Path) -> PathBuf {
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(mut resolved) => {
                for name in missing.iter().rev() {
                    resolved.push(name);
                }
                return resolved;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match (ancestor.parent(), ancestor.file_name()) {
                    (Some(parent), Some(name)) if parent != ancestor => {
                        missing.push(name);
                        ancestor = parent;
                    }
                    _ => return path.to_path_buf(),
                }
            }
            // Unknown identity must not be treated as evidence of safety.
            Err(_) => return PathBuf::from("/"),
        }
    }
}

fn canonical_or_lexical(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    }
}

/// `rustain doctor`'s sandbox row and the sandbox its MCP probe spawns under,
/// from the same resolver the sessions use. When `[sandbox]` refuses the
/// session (a required Landlock is missing) the probe gets `Err` and starts
/// no server (Story 23.1 review CR231-01).
pub fn doctor_sandbox_check(
    app_config: &AppConfig,
    workspace: &Path,
    probe: &SandboxProbe,
) -> crate::adapters::cli::doctor::SandboxCheck {
    let resolved = (|| -> anyhow::Result<_> {
        let resolved = resolve_sandbox(app_config, workspace, PermissionMode::Normal, probe)?;
        if matches!(resolved.session.status, SandboxStatus::Enforced { .. }) {
            let store =
                crate::infrastructure::session_store::SessionStoreAddress::resolve(workspace)?;
            resolved.verify_session_store(&store, workspace)?;
        }
        Ok(resolved)
    })();
    crate::adapters::cli::doctor::SandboxCheck {
        adapter: app_config.sandbox.adapter.clone(),
        mcp: match &resolved {
            Ok(r) => Ok(Some((Arc::clone(&r.manager), r.session.scope.ceiling()))),
            Err(e) => Err(e.to_string()),
        },
        outcome: resolved.map(|r| r.session).map_err(|e| e.to_string()),
    }
}

/// The TUI `SetPermissionMode` arm's sandbox half (ADR-23-1-01 §6): YOLO is
/// refused while the sandbox is unavailable — the mode stays and the notice is
/// shown. Otherwise the mode is set and the Bash policy re-derived. Returns
/// whether the mode changed.
pub(crate) async fn apply_permission_mode(
    mode: PermissionMode,
    security: &dyn crate::domain::ports::SecurityPort,
    sandbox: &SandboxSession,
    sandbox_policy: &tokio::sync::RwLock<SandboxPolicy>,
    event_bus: &crate::infrastructure::runtime::event_bus::EventBus,
) -> bool {
    if mode == PermissionMode::Yolo
        && let Err(notice) = crate::domain::models::sandbox::yolo_permitted(sandbox)
    {
        let _ = event_bus.emit_domain(crate::domain::events::AppEvent::SystemNotice {
            conversation_id: None,
            level: notice.level,
            message: notice.text,
        });
        return false;
    }
    if mode != PermissionMode::Plan
        && !sandbox.scope.off
        && let Err(error) = admit_write_capability(&sandbox.scope.writable_roots)
    {
        let _ = event_bus.emit_domain(crate::domain::events::AppEvent::SystemNotice {
            conversation_id: None,
            level: crate::domain::models::NoticeLevel::Error,
            message: error.to_string(),
        });
        return false;
    }
    security.set_mode(mode);
    let new_policy = SandboxPolicy::from_mode(mode, &sandbox.scope);
    tracing::info!(
        target: "rustain::sandbox",
        mode = ?mode,
        policy = ?new_policy,
        "Sandbox policy updated on permission mode change"
    );
    *sandbox_policy.write().await = new_policy;
    true
}

#[cfg(test)]
mod tests {
    const ROOT_MOUNT: &str = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n";

    #[cfg(unix)]
    #[test]
    fn config_sources_are_resolved_hop_by_hop() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir_in(env!("HOME")).unwrap();
        let workspace = tempfile::tempdir_in(env!("HOME")).unwrap();
        let roots = vec![workspace.path().to_path_buf()];
        let out = outside.path();
        std::fs::write(out.join("real.toml"), "").unwrap();

        // Both endpoints outside the writable root, the middle link inside it: the agent
        // chooses where the operator's link ends.
        let middle = workspace.path().join("mid");
        symlink(out.join("real.toml"), &middle).unwrap();
        symlink(&middle, out.join("entry")).unwrap();
        assert!(config_exposed(&out.join("entry"), &roots));

        // A plain chain wholly outside the writable roots is accepted (absolute + relative).
        symlink(out.join("real.toml"), out.join("hop2")).unwrap();
        symlink("hop2", out.join("hop1")).unwrap();
        assert!(!config_exposed(&out.join("hop1"), &roots));

        // A loop and an over-long chain are exposed.
        symlink(out.join("loop-b"), out.join("loop-a")).unwrap();
        symlink(out.join("loop-a"), out.join("loop-b")).unwrap();
        assert!(config_exposed(&out.join("loop-a"), &roots));
        let mut previous = out.join("real.toml");
        for index in 0..=MAX_LINK_HOPS + 1 {
            let link = out.join(format!("chain-{index}"));
            symlink(&previous, &link).unwrap();
            previous = link;
        }
        assert!(config_exposed(&previous, &roots));
    }

    #[cfg(unix)]
    #[test]
    fn config_sources_are_walked_physically() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir_in(env!("HOME")).unwrap();
        let workspace = tempfile::tempdir_in(env!("HOME")).unwrap();
        let roots = vec![workspace.path().to_path_buf()];
        let out = outside.path().canonicalize().unwrap();

        // (a) a regular file under an outside directory link that resolves through a
        // workspace-controlled link to another outside directory.
        let real = out.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("config.toml"), "").unwrap();
        let middle = workspace.path().join("dirlink");
        symlink(&real, &middle).unwrap();
        symlink(&middle, out.join("entry-dir")).unwrap();
        assert!(config_exposed(&out.join("entry-dir/config.toml"), &roots));

        // (b) `..` after a symlinked component is PHYSICAL: `via/../config.toml` is the
        // parent of the link's target, not of the link.
        let clean = out.join("clean");
        let nested = clean.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(clean.join("a/config.toml"), "").unwrap();
        symlink(&nested, out.join("via")).unwrap();
        assert!(!config_exposed(&out.join("via/../config.toml"), &roots));
        // The same shape whose target's parent is inside the writable root is exposed
        // although the pathname itself never mentions the workspace.
        let exposed_nested = workspace.path().join("x/y");
        std::fs::create_dir_all(&exposed_nested).unwrap();
        symlink(&exposed_nested, out.join("via-ws")).unwrap();
        assert!(config_exposed(&out.join("via-ws/../config.toml"), &roots));

        // (c) a relative link resolves against the directory that holds it.
        symlink("real/config.toml", out.join("rel-file")).unwrap();
        assert!(!config_exposed(&out.join("rel-file"), &roots));
        symlink("../outside-escape", workspace.path().join("rel")).unwrap();
        assert!(config_exposed(&workspace.path().join("rel"), &roots));

        // (d) stow-style operator links wholly outside the writable roots are accepted.
        let stow = out.join("stow");
        std::fs::create_dir_all(stow.join("pkg")).unwrap();
        std::fs::write(stow.join("pkg/config.toml"), "").unwrap();
        symlink(stow.join("pkg"), out.join("abs-dir")).unwrap();
        symlink("stow/pkg", out.join("rel-dir")).unwrap();
        symlink(stow.join("pkg/config.toml"), out.join("abs-file")).unwrap();
        symlink("stow/pkg/config.toml", out.join("rel-file2")).unwrap();
        for entry in [
            "abs-dir/config.toml",
            "rel-dir/config.toml",
            "abs-file",
            "rel-file2",
        ] {
            assert!(!config_exposed(&out.join(entry), &roots), "{entry}");
        }
        // A missing file under a clean directory is absent, under an exposed one it is not.
        assert!(!config_exposed(&out.join("clean/none.toml"), &roots));
        assert!(config_exposed(&workspace.path().join("none.toml"), &roots));
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_linked_config_file_is_exposed() {
        let outside = tempfile::tempdir_in(env!("HOME")).unwrap();
        let workspace = tempfile::tempdir_in(env!("HOME")).unwrap();
        let roots = vec![workspace.path().to_path_buf()];
        let out = outside.path().canonicalize().unwrap();
        let config = out.join("config.toml");
        std::fs::write(&config, "").unwrap();
        assert!(!config_exposed(&config, &roots));
        // A symlink to a single-link file is fine.
        std::os::unix::fs::symlink(&config, out.join("link.toml")).unwrap();
        assert!(!config_exposed(&out.join("link.toml"), &roots));
        // A second name inside the writable root edits the same inode.
        std::fs::hard_link(&config, workspace.path().join("alias.toml")).unwrap();
        assert!(config_exposed(&config, &roots));
        assert!(config_exposed(&out.join("link.toml"), &roots));
    }

    #[test]
    fn mount_aliases_are_translated_in_both_directions_and_a_bad_table_is_exposed() {
        let file = Path::new("/home/u/.config/rustain/config.toml");
        // A writable root INSIDE a bind-mounted tree: the operator's config directory is
        // bound at /srv/cfg and the root is /srv/cfg/rustain.
        let bound =
            format!("{ROOT_MOUNT}2 1 8:1 /home/u/.config /srv/cfg rw - ext4 /dev/sda1 rw\n");
        assert!(alias_in_mountinfo(
            &bound,
            file,
            &[PathBuf::from("/srv/cfg/rustain")]
        ));
        // The same root, deeper than anything the file is in, is not an alias.
        assert!(!alias_in_mountinfo(
            &bound,
            file,
            &[PathBuf::from("/srv/cfg/other")]
        ));
        // A root that is a different pathname of a directory ABOVE the file in the
        // device (a bind of /home/u at /ws/home, root /ws/home/.config).
        let above = format!("{ROOT_MOUNT}2 1 8:1 /home/u /ws/home rw - ext4 /dev/sda1 rw\n");
        assert!(alias_in_mountinfo(
            &above,
            file,
            &[PathBuf::from("/ws/home/.config")]
        ));
        assert!(!alias_in_mountinfo(
            &above,
            file,
            &[PathBuf::from("/ws/home/.cache")]
        ));
        // A root above the bind point (the other direction).
        assert!(alias_in_mountinfo(&bound, file, &[PathBuf::from("/srv")]));
        // Unparseable table lines, or no mount that holds the file at all: exposed.
        assert!(alias_in_mountinfo(
            "garbage\n",
            file,
            &[PathBuf::from("/ws")]
        ));
        assert!(alias_in_mountinfo("", file, &[PathBuf::from("/ws")]));
    }

    #[test]
    fn a_bind_mount_of_an_operator_directory_under_a_writable_root_is_an_alias() {
        let file = Path::new("/home/u/.config/rustain/config.toml");
        let roots = [PathBuf::from("/ws")];
        // No bind mount: the paths alone decide (and do not overlap).
        assert!(!alias_in_mountinfo(ROOT_MOUNT, file, &roots));
        // The operator's config directory is bind-mounted into the workspace.
        let bound = format!("{ROOT_MOUNT}2 1 8:1 /home/u/.config /ws/cfg rw - ext4 /dev/sda1 rw\n");
        assert!(alias_in_mountinfo(&bound, file, &roots));
        // The same bind of a sibling directory does not alias the file.
        let other = format!("{ROOT_MOUNT}2 1 8:1 /home/u/other /ws/cfg rw - ext4 /dev/sda1 rw\n");
        assert!(!alias_in_mountinfo(&other, file, &roots));
        // A bind of another device, or one outside every writable root, does not either.
        let foreign =
            format!("{ROOT_MOUNT}2 1 8:2 /home/u/.config /ws/cfg rw - ext4 /dev/sdb1 rw\n");
        assert!(!alias_in_mountinfo(&foreign, file, &roots));
        let outside =
            format!("{ROOT_MOUNT}2 1 8:1 /home/u/.config /srv/cfg rw - ext4 /dev/sda1 rw\n");
        assert!(!alias_in_mountinfo(&outside, file, &roots));
        // A writable root that is itself a bind of an ancestor of the file.
        let ancestor = format!("{ROOT_MOUNT}2 1 8:1 /home/u /ws rw - ext4 /dev/sda1 rw\n");
        assert!(alias_in_mountinfo(&ancestor, file, &roots));
        // Escaped spaces in mount points are decoded.
        let spaced =
            format!("{ROOT_MOUNT}2 1 8:1 /home/u/.config /ws/my\\040cfg rw - ext4 /dev/sda1 rw\n");
        assert!(alias_in_mountinfo(&spaced, file, &roots));
        // A file on a separate mount is located by that mount's own root.
        let home_fs = format!(
            "{ROOT_MOUNT}3 1 8:3 /@home /home rw - btrfs /dev/sdc rw\n4 1 8:3 /@home/u/.config /ws/c rw - btrfs /dev/sdc rw\n"
        );
        assert!(alias_in_mountinfo(&home_fs, file, &roots));
        let home_other = format!(
            "{ROOT_MOUNT}3 1 8:3 /@home /home rw - btrfs /dev/sdc rw\n4 1 8:3 /@srv /ws/c rw - btrfs /dev/sdc rw\n"
        );
        assert!(!alias_in_mountinfo(&home_other, file, &roots));
    }

    use super::*;

    #[test]
    fn the_mcp_oauth_subtree_is_in_the_credential_deny_set_in_every_build() {
        let root = crate::infrastructure::paths::mcp_oauth_root().unwrap();
        assert!(HostPaths::detect().credential_files.contains(&root));
    }

    #[test]
    fn the_conversation_attempt_namespace_is_in_the_tool_child_deny_set() {
        let root = crate::infrastructure::paths::conversation_root().unwrap();
        assert!(HostPaths::detect().credential_files.contains(&root));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_session_registry_is_denied_for_reading_but_is_not_a_credential() {
        let base = crate::adapters::local_sessions::registry::base_path().unwrap();
        let host = HostPaths::detect();
        assert!(host.private_dirs.contains(&base));
        assert!(!host.credential_files.contains(&base));
    }

    /// A registry that cannot be protected (it lies under a writable root) is reported as an
    /// unprotected path, never as an exposed credential store.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unprotectable_registry_raises_no_credential_alarm() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let registry = workspace.join("run").join("rustain").join("sessions");
        let host = HostPaths {
            private_dirs: vec![registry.clone()],
            ..HostPaths::default()
        };
        let config = crate::domain::models::SandboxConfig::default();
        let (writable, _) = writable_set(&config, &workspace, &host);
        let (_, unprotected, credentials_exposed) = deny_set(&config, &workspace, &host, &writable);
        assert!(unprotected.contains(&canonical_or_lexical(&registry)));
        assert!(!credentials_exposed);
    }

    /// A registry in the account's runtime directory is not tool-writable, so the opt-in
    /// starts on an ordinary host; one under a root a tool command can write is.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_runtime_directory_registry_is_not_tool_writable_and_one_under_the_workspace_is() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let host = HostPaths::default();
        let config = crate::domain::models::SandboxConfig::default();
        let runtime = crate::adapters::local_sessions::registry::base_from(
            Some("/run/user/1000"),
            dir.path(),
        )
        .unwrap();
        assert!(!tool_writable(&config, &workspace, &host, &runtime));
        let under_workspace = crate::adapters::local_sessions::registry::base_from(
            Some(workspace.join("run").to_str().unwrap()),
            dir.path(),
        )
        .unwrap();
        assert!(tool_writable(&config, &workspace, &host, &under_workspace));
    }

    #[test]
    fn tool_writable_judges_a_path_by_the_session_writable_set() {
        // A root inside the path: found by the physical walk, also through a link.
        let linked = tempfile::tempdir().unwrap();
        let protected = linked.path().join("protected");
        let nested = protected.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let alias = linked.path().join("alias");
        std::os::unix::fs::symlink(&protected, &alias).unwrap();
        assert!(roots_reach(&protected, std::slice::from_ref(&nested)));
        // A file root counts by where it lies, not by how many names it has.
        let inside = nested.join("record");
        std::fs::write(&inside, b"x").unwrap();
        assert!(roots_reach(&protected, std::slice::from_ref(&inside)));
        let unrelated = linked.path().join("cache");
        std::fs::write(&unrelated, b"x").unwrap();
        std::fs::hard_link(&unrelated, linked.path().join("cache-2")).unwrap();
        assert!(!roots_reach(&protected, &[unrelated]));
        assert!(roots_reach(&protected, &[alias.join("nested")]));
        assert!(!roots_reach(&nested, &[linked.path().join("elsewhere")]));
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let host = HostPaths::default();
        let config = crate::domain::models::SandboxConfig::default();
        assert!(tool_writable(
            &config,
            &workspace,
            &host,
            &workspace.join("data")
        ));
        assert!(
            tool_writable(&config, &workspace, &host, dir.path()),
            "a path that holds a writable root"
        );
        assert!(!tool_writable(
            &config,
            &workspace,
            &host,
            &outside.join("data")
        ));
        let off = crate::domain::models::SandboxConfig {
            adapter: "noop".to_owned(),
            ..config
        };
        assert!(!tool_writable(
            &off,
            &workspace,
            &host,
            &workspace.join("data")
        ));
    }

    #[test]
    fn object_identity_catches_an_alias_that_the_names_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let root = data.join("mcp-oauth");
        std::fs::create_dir_all(&root).unwrap();
        // Same object spelled differently (a stand-in for a bind mount).
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        assert!(!alias.starts_with(&root) && !root.starts_with(&alias));
        assert!(shares_object(&root, &alias), "alias of an ancestor");
        assert!(
            shares_object(&root, &alias.join("mcp-oauth")),
            "alias of the subtree"
        );
        let unrelated = dir.path().join("other");
        std::fs::create_dir(&unrelated).unwrap();
        assert!(!shares_object(&root, &unrelated));
    }

    /// Unconditional: with the sandbox off, no policy denies the store, so it is never enabled.
    #[cfg(feature = "tool-output-offload")]
    #[test]
    fn a_sandbox_that_is_off_never_denies_store_reads() {
        let namespace = Path::new("/data/session-stores");
        assert!(!ResolvedSandbox::off().denies_session_store_reads(namespace));
        let status = SandboxStatus::Enforced {
            abi: 3,
            network_enforced: true,
            unprotected: vec![PathBuf::from("/data")],
            missing_roots: vec![],
            ipc_scoped: false,
            broad_roots: vec![],
            credentials_unprotected: false,
            exposed_config: vec![],
        };
        let mut exposed = ResolvedSandbox::off();
        exposed.session.status = status;
        assert!(
            !exposed.denies_session_store_reads(namespace),
            "a path a command can still read that contains the store defeats the denial"
        );
    }

    /// A denied path carves out every directory on the way to it, one grant per entry, in every
    /// command's ruleset. A populated directory on the way costs every command; so each path
    /// of the default set is a direct child of the data directory, or names its reason here.
    #[test]
    fn the_default_deny_set_has_only_direct_children_of_the_data_directory() {
        // Reasons for a path that is not a direct child: none today.
        let reasons: &[(&str, &str)] = &[];
        let data = Path::new("/data");
        for path in HostPaths::credential_paths(data) {
            let direct = path.parent() == Some(data);
            let excused = reasons
                .iter()
                .any(|(excused, _)| Path::new(excused) == path);
            assert!(
                direct || excused,
                "{} is not a direct child of {}",
                path.display(),
                data.display()
            );
        }
    }

    #[test]
    fn the_default_deny_set_names_the_protected_task_spool() {
        let paths = HostPaths::credential_paths(Path::new("/data"));
        assert!(
            paths.contains(&PathBuf::from("/data/owned-spool")),
            "{paths:?}"
        );
        // The ordinary spool of foreground tasks is not part of it.
        assert!(!paths.contains(&PathBuf::from("/data/spool")), "{paths:?}");
    }

    #[test]
    fn the_default_deny_set_names_the_session_store_namespace() {
        let paths = HostPaths::credential_paths(Path::new("/data"));
        assert!(
            paths.contains(&PathBuf::from("/data/session-stores")),
            "{paths:?}"
        );
    }

    /// A workspace and a validated store address on a supported filesystem, or `None` (loudly
    /// skipped) when this host has none, unless `RUSTAIN_REQUIRE_STORE_FS=1`.
    fn supported_store_fixture(
        name: &str,
    ) -> Option<(
        tempfile::TempDir,
        crate::infrastructure::session_store::SessionStoreAddress,
    )> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(dir) = env_var_trimmed("RUSTAIN_TEST_STORE_DIR") {
            candidates.push(PathBuf::from(dir));
        }
        if let Some(home) = dirs::home_dir() {
            candidates.push(home);
        }
        candidates.push(std::env::temp_dir());
        for base in candidates {
            let Ok(dir) = tempfile::Builder::new()
                .prefix("rustain-offload-store")
                .tempdir_in(&base)
            else {
                continue;
            };
            let workspace = dir.path().join("ws");
            if std::fs::create_dir(&workspace).is_err() {
                continue;
            }
            if let Ok(address) =
                crate::infrastructure::session_store::SessionStoreAddress::resolve_at(
                    &workspace,
                    dir.path().join("data"),
                )
            {
                return Some((dir, address));
            }
        }
        assert!(
            env_var_trimmed("RUSTAIN_REQUIRE_STORE_FS").as_deref() != Some("1"),
            "{name}: no supported protected-store filesystem found"
        );
        eprintln!(
            "SKIPPED {name}: no supported protected-store filesystem (set RUSTAIN_TEST_STORE_DIR; \
             RUSTAIN_REQUIRE_STORE_FS=1 makes this a failure)"
        );
        None
    }

    /// The production binding, in this build, with the sandbox off: offload is never enabled,
    /// whatever the feature (the default build never enables it at all).
    #[test]
    fn offload_stays_off_without_an_enforcing_storage_binding() {
        let name = "offload_stays_off_without_an_enforcing_storage_binding";
        let Some((_dir, address)) = supported_store_fixture(name) else {
            return;
        };
        let storage =
            crate::adapters::filesystem::FileSystemStorage::new(address.sessions().to_path_buf());
        let security: Arc<dyn crate::domain::ports::SecurityPort> =
            Arc::new(crate::adapters::noop::NoOpSecurity);
        let bound = ResolvedSandbox::off()
            .bind_workspace_storage(storage, security, &address)
            .unwrap();
        assert_eq!(
            crate::domain::ports::StoragePort::tool_output_threshold(&bound),
            None,
            "a host without an enforcing binding neither writes nor reads offloaded output"
        );
    }

    fn host(root: &Path) -> HostPaths {
        let home = root.join("home");
        let data = home.join(".rustain");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(home.join(".cache")).unwrap();
        HostPaths {
            home: Some(home.clone()),
            temp_dirs: vec![root.join("tmp")],
            device_files: vec![PathBuf::from("/dev/null")],
            cache_dirs: vec![home.join(".cache"), home.join(".npm")],
            credential_files: vec![data.join("auth.json")],
            private_dirs: vec![],
        }
    }

    fn config(adapter: &str) -> AppConfig {
        let mut config = AppConfig::default();
        config.sandbox.adapter = adapter.to_string();
        config
    }

    fn probe(root: &Path, landlock: LandlockProbe) -> SandboxProbe {
        SandboxProbe {
            landlock,
            host: host(root),
            inject_not_enforced: false,
            macos: Default::default(),
        }
    }

    #[test]
    fn child_roots_hold_the_checkout_and_drop_every_overlap_with_protected_paths() {
        let roots = vec![
            PathBuf::from("/ws"),
            PathBuf::from("/tmp"),
            PathBuf::from("/data/store/inner"),
            PathBuf::from("/home/u/.cache"),
            PathBuf::from("/dev/null"),
        ];
        let protected = vec![
            PathBuf::from("/ws"),
            PathBuf::from("/tmp/rustain/worktrees"),
            PathBuf::from("/data/store"),
        ];
        let checkout = PathBuf::from("/tmp/rustain/worktrees/run-a/checkouts/c1");
        let child = child_writable_roots(&roots, &checkout, &protected);
        assert_eq!(
            child,
            vec![checkout, PathBuf::from("/dev/null")],
            "every directory root is dropped; only the device file survives"
        );
    }

    #[test]
    fn directory_roots_are_never_granted_so_aliases_and_separate_git_dirs_cannot_leak() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&source, &alias).unwrap();
        let inner_alias = alias.join("nested");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let checkout = dir.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        let child = child_writable_roots(
            &[alias.clone(), inner_alias, other.clone()],
            &checkout,
            &[source],
        );
        assert_eq!(
            child,
            vec![checkout],
            "a symlink or bind alias of the source, a directory holding the source's \
             separate Git directory, and an unrelated directory are all dropped"
        );
        assert!(other.is_dir());
    }

    #[test]
    fn the_live_session_policy_narrows_the_childs_ceiling() {
        let ceiling = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/c")],
            read_only_paths: Vec::new(),
            network: true,
        };
        let read_only = SandboxPolicy::ReadOnly { network: false };
        assert_eq!(
            narrowed_to_live(&ceiling, &read_only),
            Some(SandboxPolicy::ReadOnly { network: false })
        );
        let write_no_net = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/s")],
            read_only_paths: Vec::new(),
            network: false,
        };
        assert_eq!(
            narrowed_to_live(&ceiling, &write_no_net),
            Some(SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![PathBuf::from("/c")],
                read_only_paths: Vec::new(),
                network: false,
            }),
            "the child keeps its own roots, never the session's"
        );
        assert_eq!(
            narrowed_to_live(&SandboxPolicy::Permissive, &read_only),
            None
        );
    }

    struct RecordingSandbox(tokio::sync::Mutex<Vec<SandboxPolicy>>);

    #[async_trait::async_trait]
    impl SandboxManager for RecordingSandbox {
        fn kind(&self) -> crate::domain::models::sandbox::SandboxAdapterKind {
            crate::domain::models::sandbox::SandboxAdapterKind::Landlock
        }
        async fn apply(
            &self,
            _cmd: &mut tokio::process::Command,
            policy: &SandboxPolicy,
        ) -> Result<(), crate::domain::models::sandbox::SandboxError> {
            self.0.lock().await.push(policy.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_running_child_follows_a_session_switch_to_read_only_at_its_next_command() {
        let inner = Arc::new(RecordingSandbox(Default::default()));
        let live = Arc::new(tokio::sync::RwLock::new(SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/s")],
            read_only_paths: Vec::new(),
            network: true,
        }));
        let ceiling = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/c")],
            read_only_paths: Vec::new(),
            network: true,
        };
        let tracked = TrackedChildSandbox {
            inner: inner.clone(),
            ceiling,
        };
        let mut cmd = tokio::process::Command::new("true");
        tracked
            .apply(&mut cmd, &live.read().await.clone())
            .await
            .unwrap();
        *live.write().await = SandboxPolicy::ReadOnly { network: false };
        tracked
            .apply(&mut cmd, &live.read().await.clone())
            .await
            .unwrap();
        let seen = inner.0.lock().await.clone();
        assert!(matches!(seen[0], SandboxPolicy::WorkspaceWrite { .. }));
        assert_eq!(seen[1], SandboxPolicy::ReadOnly { network: false });
    }

    #[test]
    fn a_worktree_child_is_refused_without_an_enforcing_sandbox_even_in_yolo() {
        let dir = tempfile::tempdir().unwrap();
        let off = ResolvedSandbox::off();
        let error = off.for_child_checkout(dir.path(), &[]).unwrap_err();
        assert!(matches!(
            error,
            SandboxResolveError::WorkspaceAuthority { .. }
        ));
    }

    #[test]
    fn noop_is_off_and_permissive() {
        let dir = tempfile::tempdir().unwrap();
        let r = resolve_sandbox(
            &config("noop"),
            dir.path(),
            PermissionMode::Yolo,
            &probe(dir.path(), LandlockProbe::Available { abi: 4 }),
        )
        .unwrap();
        assert_eq!(r.policy, SandboxPolicy::Permissive);
        assert_eq!(r.session, SandboxSession::off());
        assert_eq!(
            r.manager.kind(),
            crate::domain::models::sandbox::SandboxAdapterKind::NoOp
        );
    }

    #[test]
    fn writable_set_holds_workspace_temp_devices_caches_and_configured_roots() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
        std::fs::create_dir_all(dir.path().join("extra")).unwrap();
        let mut cfg = config("auto");
        cfg.sandbox.writable_roots = vec![PathBuf::from("../extra"), PathBuf::from("~/missing")];
        let p = probe(
            dir.path(),
            LandlockProbe::Unavailable { reason: "x".into() },
        );
        let (roots, missing) = writable_set(&cfg.sandbox, &ws, &p.host);
        let canon = |p: PathBuf| std::fs::canonicalize(p).unwrap();
        assert_eq!(
            roots,
            vec![
                canon(ws.clone()),
                canon(dir.path().join("tmp")),
                PathBuf::from("/dev/null"),
                canon(dir.path().join("home/.cache")),
                canon(dir.path().join("extra")),
            ]
        );
        assert_eq!(
            missing,
            vec![
                dir.path().join("home/.npm"),
                dir.path().join("home/missing")
            ]
        );
    }

    #[test]
    fn auto_without_landlock_is_unavailable_and_workspace_write() {
        let dir = tempfile::tempdir().unwrap();
        let r = resolve_sandbox(
            &config("auto"),
            dir.path(),
            PermissionMode::Yolo,
            &probe(
                dir.path(),
                LandlockProbe::Unavailable {
                    reason: "Landlock is not built into this kernel".into(),
                },
            ),
        )
        .unwrap();
        assert_eq!(
            r.session.status,
            SandboxStatus::Unavailable {
                reason: "Landlock is not built into this kernel".into()
            }
        );
        assert!(matches!(r.policy, SandboxPolicy::WorkspaceWrite { .. }));
        assert_eq!(
            r.manager.kind(),
            crate::domain::models::sandbox::SandboxAdapterKind::NoOp
        );
    }

    #[test]
    fn required_landlock_without_landlock_is_a_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        for landlock in [
            LandlockProbe::Unavailable {
                reason: "Landlock is disabled at boot".into(),
            },
            LandlockProbe::NotSupported { os: "macos".into() },
        ] {
            let err = resolve_sandbox(
                &config("landlock"),
                dir.path(),
                PermissionMode::Normal,
                &probe(dir.path(), landlock),
            )
            .unwrap_err();
            assert!(
                matches!(err, SandboxResolveError::LandlockRequired { .. }),
                "{err}"
            );
            assert!(
                err.to_string()
                    .starts_with("[sandbox].adapter = \"landlock\" requires Landlock, but ")
            );
        }
    }

    #[test]
    fn auto_on_another_os_is_not_supported() {
        let dir = tempfile::tempdir().unwrap();
        let r = resolve_sandbox(
            &config("auto"),
            dir.path(),
            PermissionMode::Yolo,
            &probe(
                dir.path(),
                LandlockProbe::NotSupported { os: "macos".into() },
            ),
        )
        .unwrap();
        assert_eq!(
            r.session.status,
            SandboxStatus::NotSupported { os: "macos".into() }
        );
    }

    #[test]
    fn unknown_adapter_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_sandbox(
            &config("selinux"),
            dir.path(),
            PermissionMode::Normal,
            &probe(dir.path(), LandlockProbe::Available { abi: 4 }),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown sandbox adapter `selinux`")
        );
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[test]
    fn enforced_status_splits_the_deny_set_by_writable_roots() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let mut cfg = config("auto");
        cfg.sandbox.deny_read = vec![PathBuf::from("secret.txt"), PathBuf::from("~/.ssh")];
        cfg.sandbox.network = false;
        let p = probe(dir.path(), LandlockProbe::Available { abi: 3 });
        let r = resolve_sandbox(&cfg, &ws, PermissionMode::Normal, &p).unwrap();
        match r.session.status {
            SandboxStatus::Enforced {
                abi,
                network_enforced,
                unprotected,
                ..
            } => {
                assert_eq!(abi, 3);
                assert!(!network_enforced, "network=false on ABI 3 is not enforced");
                assert_eq!(
                    unprotected,
                    vec![std::fs::canonicalize(&ws).unwrap().join("secret.txt")]
                );
            }
            other => panic!("expected Enforced, got {other:?}"),
        }
        let (protected, _, exposed) =
            deny_set(&cfg.sandbox, &ws, &p.host, &r.session.scope.writable_roots);
        let home = std::fs::canonicalize(dir.path().join("home")).unwrap();
        assert_eq!(
            protected,
            vec![home.join(".rustain/auth.json"), home.join(".ssh")]
        );
        assert!(!exposed, "the credential store lies outside W");
    }

    /// CR231-06 / L1: a denied directory that contains a writable root stays
    /// denied, and the writable subtree inside it is reported as readable.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[test]
    fn a_denied_directory_containing_a_writable_root_reports_the_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let ws = home.join("project");
        std::fs::create_dir_all(&ws).unwrap();
        let mut cfg = config("auto");
        cfg.sandbox.deny_read = vec![PathBuf::from("~")];
        let p = probe(dir.path(), LandlockProbe::Available { abi: 6 });
        let r = resolve_sandbox(&cfg, &ws, PermissionMode::Normal, &p).unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        let (protected, unprotected, _) =
            deny_set(&cfg.sandbox, &ws, &p.host, &r.session.scope.writable_roots);
        assert!(protected.contains(&canon(&home)), "{protected:?}");
        match r.session.status {
            SandboxStatus::Enforced { unprotected, .. } => {
                assert!(unprotected.contains(&canon(&ws)), "{unprotected:?}");
                assert!(
                    unprotected.contains(&canon(&home.join(".cache"))),
                    "{unprotected:?}"
                );
            }
            other => panic!("expected Enforced, got {other:?}"),
        }
        assert!(unprotected.contains(&canon(&ws)));
    }

    /// M3: a workspace that is the home directory bounds nothing: warning and
    /// YOLO refused; the credential store inside it is reported readable.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[test]
    fn a_home_or_root_workspace_is_broad_and_refuses_yolo() {
        let dir = tempfile::tempdir().unwrap();
        let p = probe(dir.path(), LandlockProbe::Available { abi: 6 });
        let home = dir.path().join("home");
        for workspace in [home.clone(), dir.path().to_path_buf()] {
            let r =
                resolve_sandbox(&config("auto"), &workspace, PermissionMode::Normal, &p).unwrap();
            match &r.session.status {
                SandboxStatus::Enforced {
                    broad_roots,
                    credentials_unprotected,
                    ..
                } => {
                    assert_eq!(
                        broad_roots,
                        &vec![std::fs::canonicalize(&workspace).unwrap()]
                    );
                    assert!(*credentials_unprotected);
                }
                other => panic!("expected Enforced, got {other:?}"),
            }
            assert!(crate::domain::models::yolo_permitted(&r.session).is_err());
            assert_eq!(
                r.session.notice().level,
                crate::domain::models::NoticeLevel::Advisory
            );
        }
        // A workspace beside home is bounded.
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let r = resolve_sandbox(&config("auto"), &ws, PermissionMode::Normal, &p).unwrap();
        assert!(crate::domain::models::yolo_permitted(&r.session).is_ok());
    }

    fn unavailable_probe(root: &Path) -> SandboxProbe {
        probe(
            root,
            LandlockProbe::Unavailable {
                reason: "Landlock is not built into this kernel".into(),
            },
        )
    }

    /// K7 (AC7), `ask`: the YOLO composition refuses an unavailable sandbox
    /// with the notice; with the sandbox configured off, YOLO composes.
    #[test]
    fn k7_ask_yolo_composition_is_refused_while_the_sandbox_is_unavailable() {
        use crate::domain::errors::AdapterCompositionError;
        use crate::infrastructure::composition::build_cli_core_with_sandbox;
        // Run with a private data root without racing the lib suite's global env fixtures.
        const CHILD: &str = "RUSTAIN_TEST_K7_ASK_CHILD";
        if env_var_trimmed(CHILD).is_none() {
            let data = tempfile::tempdir_in(env!("HOME")).unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::k7_ask_yolo_composition_is_refused_while_the_sandbox_is_unavailable"
                    )
                    .split_once("::")
                    .unwrap()
                    .1,
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("RUSTAIN_DATA_DIR", data.path())
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed; 0 failed"),
                "{}\n{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let p = unavailable_probe(dir.path());
        let persona = || Arc::new(crate::adapters::noop::NoOpPersona);
        let refused = build_cli_core_with_sandbox(&config("auto"), dir.path(), true, persona(), &p);
        match refused {
            Err(AdapterCompositionError::Sandbox(text)) => assert_eq!(
                text,
                SandboxStatus::Unavailable {
                    reason: "Landlock is not built into this kernel".into()
                }
                .notice()
                .text
            ),
            Err(other) => panic!("expected the sandbox refusal, got {other}"),
            Ok(_) => panic!("YOLO must be refused while the sandbox is unavailable"),
        }
        // Normal mode runs unconfined (fail-open exception), YOLO with noop composes.
        assert!(
            build_cli_core_with_sandbox(&config("auto"), dir.path(), false, persona(), &p).is_ok()
        );
        let (_, session) =
            build_cli_core_with_sandbox(&config("noop"), dir.path(), true, persona(), &p)
                .expect("noop YOLO composes");
        assert_eq!(session.status, SandboxStatus::Off);
    }

    /// K7 (AC7), TUI: the `SetPermissionMode` arm's handler keeps the mode and
    /// emits the notice; with the sandbox off, YOLO is applied.
    #[tokio::test]
    async fn k7_tui_mode_arm_keeps_the_mode_and_shows_the_notice() {
        use crate::domain::ports::SecurityPort;
        let dir = tempfile::tempdir().unwrap();
        let p = unavailable_probe(dir.path());
        let resolved =
            resolve_sandbox(&config("auto"), dir.path(), PermissionMode::Normal, &p).unwrap();
        let security = crate::adapters::security_adapter::SecurityAdapter::new(dir.path().into());
        let (bus, mut rx) = crate::infrastructure::runtime::event_bus::EventBus::new(8);
        let cell = resolved.policy_cell();
        let applied = apply_permission_mode(
            PermissionMode::Yolo,
            &security,
            &resolved.session,
            &cell,
            &bus,
        )
        .await;
        assert!(!applied);
        assert_eq!(security.current_mode(), PermissionMode::Normal);
        assert_eq!(*cell.read().await, resolved.policy);
        match rx.try_recv() {
            Ok(crate::domain::events::AppEvent::SystemNotice { message, .. }) => {
                assert_eq!(message, resolved.session.notice().text)
            }
            other => panic!("expected the sandbox notice, got {other:?}"),
        }

        let off = resolve_sandbox(&config("noop"), dir.path(), PermissionMode::Normal, &p).unwrap();
        let applied =
            apply_permission_mode(PermissionMode::Yolo, &security, &off.session, &cell, &bus).await;
        assert!(applied);
        assert_eq!(security.current_mode(), PermissionMode::Yolo);
        assert!(rx.try_recv().is_err(), "no notice when YOLO is allowed");
    }

    /// K9 (AC6): tools composed from `daemon_compose_context` confine Bash.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[tokio::test]
    async fn k9_daemon_tools_confine_bash() {
        use crate::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
        if !require_landlock("k9_daemon_tools_confine_bash", MIN_ABI) {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        // W = the workspace and /dev/null only, so `outside` is not in it.
        let p = SandboxProbe {
            landlock: LandlockProbe::detect(),
            host: HostPaths {
                home: None,
                temp_dirs: vec![],
                device_files: vec![PathBuf::from("/dev/null")],
                cache_dirs: vec![],
                credential_files: vec![],
                private_dirs: vec![],
            },
            inject_not_enforced: false,
            macos: Default::default(),
        };
        let resolved =
            resolve_sandbox(&config("auto"), ws.path(), PermissionMode::Normal, &p).unwrap();
        let out = std::fs::canonicalize(outside.path()).unwrap();
        assert!(
            !resolved
                .session
                .scope
                .writable_roots
                .iter()
                .any(|r| out.starts_with(r)),
            "precondition: the outside dir is not under W"
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = crate::infrastructure::composition::daemon_compose_context(
            ws.path(),
            ws.path(),
            Arc::new(crate::adapters::noop::NoOpStorage),
            tx,
            "passthrough".into(),
            None,
            Arc::new(crate::adapters::rap::PeerTopicStore::new()),
            Vec::new(),
            true,
            &resolved,
        );
        let tools =
            crate::infrastructure::composition::build_tools("builtin-only", None, &ctx).unwrap();
        let bash = |command: String| {
            let tools = Arc::clone(&tools);
            async move {
                match tools
                    .execute(
                        "Bash",
                        serde_json::json!({ "command": command }),
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await
                {
                    Ok(r) => !r.is_error,
                    Err(_) => false,
                }
            }
        };
        assert!(!bash(format!("echo x > '{}/f'", out.display())).await);
        assert!(!out.join("f").exists());
        assert!(bash(format!("echo x > '{}/f'", ws.path().display())).await);
        assert!(ws.path().join("f").exists());
    }

    #[test]
    fn write_capability_exposing_the_hook_registration_location_is_never_admitted() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(home.path()).unwrap();
        let registration = home.join(".config/rustain/hooks.toml");
        let project = home.join("project");
        let config = home.join(".config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let roots = |paths: &[&Path]| paths.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>();
        let admit =
            |paths: &[&Path]| admit_write_capability_for(Some(&registration), None, &roots(paths));
        // The file and `.config/rustain` are absent; a root holding the home directory, the
        // config directory or `/` is refused whatever mode the session starts in.
        assert!(!registration.exists());
        for exposed in [&home, &config, &PathBuf::from("/")] {
            assert!(
                matches!(
                    admit(&[exposed]),
                    Err(SandboxResolveError::HookRegistrationExposed)
                ),
                "{exposed:?}"
            );
        }
        assert!(matches!(
            admit(&[&project, &home]),
            Err(SandboxResolveError::HookRegistrationExposed)
        ));
        // A project below home that does not contain the configuration directory is accepted.
        assert!(admit(&[&project]).is_ok());
        // Identity, not spelling: a root that *is* an ancestor under another name (a bind mount
        // is the same device and inode; a link resolves to it) is exposed, though it matches
        // neither the registration nor its immediate parent (`.config/rustain` is absent).
        let alias = home.join("elsewhere");
        symlink(&config, &alias).unwrap();
        assert!(matches!(
            admit(&[&alias]),
            Err(SandboxResolveError::HookRegistrationExposed)
        ));
        // The registration directory is a link to a dotfiles tree and nothing is registered: a
        // session rooted at `.config` can still replace that link with a directory of its own
        // (the leaf is absent beneath a resolving link), so it is refused.
        let dotfiles = home.join("dotfiles/rustain");
        std::fs::create_dir_all(&dotfiles).unwrap();
        symlink(&dotfiles, config.join("rustain")).unwrap();
        assert!(!dotfiles.join("hooks.toml").exists());
        assert!(matches!(
            admit(&[&config]),
            Err(SandboxResolveError::HookRegistrationExposed)
        ));
        // Control: a root that holds neither the link, its directory nor the real tree.
        assert!(admit(&[&project]).is_ok());
        // No platform location: nothing to protect.
        assert!(admit_write_capability_for(None, None, &roots(&[&home])).is_ok());
    }

    /// The conversation directory is protected from every write-capable session of the
    /// account, whatever its roots: refused when a root is it, holds it or lies inside it
    /// (also through a link), admitted when it does not exist, and the hook rule is
    /// unaffected.
    #[test]
    fn a_root_that_reaches_an_existing_conversation_directory_is_refused() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let data = base.join("data");
        let conversation = data.join("conversation");
        let inside = conversation.join("scopes");
        let sibling = base.join("project");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let roots = |paths: &[&Path]| paths.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>();
        let admit = |paths: &[&Path], conversation: Option<&Path>| {
            admit_write_capability_for(None, conversation, &roots(paths))
        };
        for reaching in [&conversation, &data, &base, &inside] {
            assert!(
                matches!(
                    admit(&[&sibling, reaching], Some(&conversation)),
                    Err(SandboxResolveError::ConversationNamespaceExposed)
                ),
                "{reaching:?}"
            );
        }
        // Another spelling of the same directory, and a root inside it reached by a link.
        let alias = base.join("alias");
        symlink(&conversation, &alias).unwrap();
        for aliased in [alias.clone(), alias.join("scopes")] {
            assert!(
                matches!(
                    admit(&[&aliased], Some(&conversation)),
                    Err(SandboxResolveError::ConversationNamespaceExposed)
                ),
                "{aliased:?}"
            );
        }
        // An unrelated root is admitted, and so is any root while the directory is absent.
        assert!(admit(&[&sibling], Some(&conversation)).is_ok());
        assert!(
            admit(&[&base], None).is_ok(),
            "an absent directory protects nothing"
        );
        // The hook rule stays what it was.
        let registration = base.join(".config/rustain/hooks.toml");
        assert!(matches!(
            admit_write_capability_for(Some(&registration), Some(&conversation), &roots(&[&base])),
            Err(SandboxResolveError::HookRegistrationExposed)
        ));
    }

    /// The conversation rule applies at session start and at a mode change, the two places
    /// that derive write capability from roots.
    #[test]
    #[serial_test::serial(rustain_data_dir)]
    fn a_session_whose_root_reaches_the_conversation_directory_is_refused_at_start_and_mode_change()
    {
        let data = tempfile::tempdir().unwrap();
        let data = std::fs::canonicalize(data.path()).unwrap();
        // SAFETY: serialized on the data-dir variable, as the other tests that set it.
        unsafe {
            std::env::set_var("RUSTAIN_DATA_DIR", &data);
        }
        let probe = SandboxProbe {
            landlock: LandlockProbe::Unavailable {
                reason: "test".into(),
            },
            host: HostPaths::default(),
            inject_not_enforced: false,
            macos: Default::default(),
        };
        let start = |mode| resolve_sandbox(&AppConfig::default(), &data, mode, &probe);
        // Without the directory the same session is admitted, in every mode.
        for mode in [PermissionMode::Plan, PermissionMode::Normal] {
            assert!(start(mode).is_ok(), "{mode:?}");
        }
        assert!(admit_write_capability(std::slice::from_ref(&data)).is_ok());
        let admitted = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![data.clone()],
            read_only_paths: Vec::new(),
            network: false,
        };
        assert!(admit_launch(&admitted).is_ok());

        let conversation = data.join("conversation");
        std::fs::create_dir(&conversation).unwrap();
        // The session admitted a moment ago launches no writer any more, only a reader.
        assert!(admit_launch(&admitted).is_err());
        assert!(admit_launch(&SandboxPolicy::ReadOnly { network: false }).is_ok());
        // The session's workspace holds the directory: refused at start, in every mode.
        for mode in [PermissionMode::Plan, PermissionMode::Normal] {
            assert!(
                matches!(
                    start(mode),
                    Err(SandboxResolveError::ConversationNamespaceExposed)
                ),
                "{mode:?}"
            );
        }
        // A mode change re-derives the write policy through the same admission, for a root
        // that is, holds or lies inside the directory.
        for root in [&data, &conversation, &conversation.join("scopes")] {
            assert!(
                matches!(
                    admit_write_capability(std::slice::from_ref(root)),
                    Err(SandboxResolveError::ConversationNamespaceExposed)
                ),
                "{root:?}"
            );
        }
        unsafe {
            std::env::remove_var("RUSTAIN_DATA_DIR");
        }
    }

    /// Both refusals are given in every mode, plan mode included (the tests above), so
    /// neither may advise plan mode as a way out.
    #[test]
    fn a_refusal_that_holds_in_every_mode_does_not_advise_plan_mode() {
        for error in [
            SandboxResolveError::HookRegistrationExposed,
            SandboxResolveError::ConversationNamespaceExposed,
        ] {
            assert!(
                !error.to_string().to_lowercase().contains("plan mode"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_session_exposing_the_registration_is_refused_at_start_in_every_mode() {
        // The real registration location of this host, never written: only the root decides.
        let Some(config) = dirs::config_dir() else {
            return;
        };
        let Some(home) = config
            .parent()
            .map(Path::to_path_buf)
            .filter(|p| p.is_dir())
        else {
            return;
        };
        let probe = SandboxProbe {
            landlock: LandlockProbe::Unavailable {
                reason: "test".into(),
            },
            host: HostPaths::default(),
            inject_not_enforced: false,
            macos: Default::default(),
        };
        // A workspace that contains the configuration directory: starting in Plan (a plan
        // approval would later grant writes) or in a writing mode is refused alike, and the
        // stdio-MCP workspace-write ceiling is derived from the same refused scope.
        for mode in [
            PermissionMode::Plan,
            PermissionMode::Normal,
            PermissionMode::Yolo,
        ] {
            let refused = resolve_sandbox(&AppConfig::default(), &home, mode, &probe);
            assert!(
                matches!(refused, Err(SandboxResolveError::HookRegistrationExposed)),
                "{mode:?}"
            );
        }
    }

    // ---- Story 23.16: macOS profile translation, status and refusal path ----

    #[derive(Debug, Default)]
    struct RecordingApplier {
        profiles: std::sync::Mutex<Vec<String>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test recorder, short sync critical section, never across .await (Story 23.16)
    }

    impl MacosApplier for RecordingApplier {
        fn apply_profile(
            &self,
            _cmd: &mut tokio::process::Command,
            profile: &str,
        ) -> Result<(), crate::domain::models::sandbox::SandboxError> {
            self.profiles.lock().unwrap().push(profile.to_string());
            Ok(())
        }
    }

    fn macos_probe(root: &Path, macos: MacosProbe) -> SandboxProbe {
        let mut p = probe(root, LandlockProbe::NotSupported { os: "macos".into() });
        p.macos = macos;
        p
    }

    fn macos_available(applier: &Arc<RecordingApplier>) -> MacosProbe {
        MacosProbe::Available {
            mechanism: "Seatbelt".into(),
            applier: Arc::clone(applier) as Arc<dyn MacosApplier>,
        }
    }

    const MODES: [PermissionMode; 4] = [
        PermissionMode::Plan,
        PermissionMode::Normal,
        PermissionMode::AutoEdit,
        PermissionMode::Yolo,
    ];

    /// The text the resolved manager hands its applier for the resolved policy.
    async fn applied_profile(resolved: &ResolvedSandbox, applier: &RecordingApplier) -> String {
        let mut cmd = tokio::process::Command::new("/bin/true");
        resolved
            .manager
            .apply(&mut cmd, &resolved.policy)
            .await
            .expect("the enforced macOS manager applies");
        applier.profiles.lock().unwrap().last().cloned().unwrap()
    }

    /// AC1: the complete deny set reaches the profile through `resolve_sandbox`: an in-W
    /// credential, a credential temp file that does not exist, a configured in-W path, the
    /// session-store namespace and the OAuth subtree. Linux would move the in-W ones to
    /// `unprotected`; the macOS status reports nothing unprotected because the profile
    /// carries them all.
    #[tokio::test]
    async fn the_macos_profile_carries_the_complete_unfiltered_deny_set() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ws = std::fs::canonicalize(&ws).unwrap();
        let mut p = macos_probe(dir.path(), MacosProbe::NotSupported);
        let data = p.host.home.clone().unwrap().join(".rustain");
        let data = std::fs::canonicalize(&data).unwrap();
        std::fs::write(ws.join("creds.json"), "x").unwrap();
        p.host.credential_files = vec![
            data.join("auth.json"),
            data.join("auth.json.tmp"),
            ws.join("creds.json"),
            ws.join("creds.json.tmp"),
            data.join("session-stores"),
            data.join("mcp-oauth"),
        ];
        let applier = Arc::new(RecordingApplier::default());
        p.macos = macos_available(&applier);
        let mut cfg = config("auto");
        cfg.sandbox.deny_read = vec![ws.join("notes-private.txt")];
        for mode in MODES {
            let r = resolve_sandbox(&cfg, &ws, mode, &p).unwrap();
            assert!(
                matches!(r.session.status, SandboxStatus::MacosEnforced { .. }),
                "{:?}",
                r.session.status
            );
            assert_eq!(
                r.manager.kind(),
                crate::domain::models::sandbox::SandboxAdapterKind::MacosSeatbelt
            );
            let text = applied_profile(&r, &applier).await;
            let (writes, denies) = profile_operands(&text);
            for denied in [
                data.join("auth.json"),
                data.join("auth.json.tmp"),
                ws.join("creds.json"),
                ws.join("creds.json.tmp"),
                data.join("session-stores"),
                data.join("mcp-oauth"),
                ws.join("notes-private.txt"),
            ] {
                let denied = denied.display().to_string();
                assert!(
                    denies.contains(&denied),
                    "{mode:?}: {denied} not an operand of the deny rule in\n{text}"
                );
                assert!(
                    !writes.contains(&denied),
                    "{mode:?}: {denied} is granted write in\n{text}"
                );
            }
        }
    }

    /// The quoted operands of the profile's write grants and of its
    /// `deny file-read* file-write*` rules.
    fn profile_operands(profile: &str) -> (Vec<String>, Vec<String>) {
        let quoted = |line: &str| -> Vec<String> {
            line.split('"')
                .skip(1)
                .step_by(2)
                .map(String::from)
                .collect()
        };
        let (mut writes, mut denies) = (Vec::new(), Vec::new());
        for line in profile.lines().filter(|l| !l.starts_with(';')) {
            if line.starts_with("(allow file-write*") {
                writes.extend(quoted(line));
            } else if line.starts_with("(deny file-read* file-write*") {
                denies.extend(quoted(line));
            }
        }
        (writes, denies)
    }

    /// AC1/AC3: a deny path below a symlinked directory with two missing trailing
    /// components is emitted by its physical location, and the status is enforced.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_deny_path_below_a_symlinked_dir_is_emitted_physically() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let applier = Arc::new(RecordingApplier::default());
        let mut cfg = config("auto");
        cfg.sandbox.deny_read = vec![link.join("missing-a").join("missing-b")];
        let r = resolve_sandbox(
            &cfg,
            &ws,
            PermissionMode::Normal,
            &macos_probe(dir.path(), macos_available(&applier)),
        )
        .unwrap();
        assert!(
            matches!(r.session.status, SandboxStatus::MacosEnforced { .. }),
            "{:?}",
            r.session.status
        );
        let (_, denies) = profile_operands(&applied_profile(&r, &applier).await);
        let physical = real
            .join("missing-a")
            .join("missing-b")
            .display()
            .to_string();
        assert!(denies.contains(&physical), "{denies:?}");
        assert!(
            !denies.iter().any(|d| d.contains("/link/")),
            "the symlink spelling must not appear: {denies:?}"
        );
    }

    /// AC1: policy parity at the resolver front door, per mode.
    #[tokio::test]
    async fn the_macos_profile_writes_only_to_the_writable_set_per_mode() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let applier = Arc::new(RecordingApplier::default());
        let p = macos_probe(dir.path(), macos_available(&applier));
        let home = std::fs::canonicalize(p.host.home.clone().unwrap()).unwrap();
        for mode in MODES {
            let r = resolve_sandbox(&config("auto"), &ws, mode, &p).unwrap();
            let text = applied_profile(&r, &applier).await;
            let writes: Vec<&str> = text
                .lines()
                .filter(|l| l.starts_with("(allow file-write*") && l.contains("(subpath"))
                .collect();
            if mode == PermissionMode::Plan {
                assert!(writes.is_empty(), "{text}");
                continue;
            }
            assert_eq!(writes.len(), 1, "{text}");
            for root in &r.session.scope.writable_roots {
                assert!(writes[0].contains(&format!("(subpath \"{}\")", root.display())));
            }
            assert!(
                !writes[0].contains(&format!("(subpath \"{}\")", home.display())),
                "no write grant for the home directory: {text}"
            );
            let rules: String = text.lines().filter(|l| !l.starts_with(';')).collect();
            assert!(rules.contains("(deny network*)") == !r.session.scope.network);
        }
    }

    /// AC4 (i)-(iii) and the dormant state, in every permission mode.
    #[tokio::test]
    async fn auto_on_macos_enforces_refuses_or_stays_dormant() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let applier = Arc::new(RecordingApplier::default());
        for mode in MODES {
            // (i) a working applier.
            let r = resolve_sandbox(
                &config("auto"),
                &ws,
                mode,
                &macos_probe(dir.path(), macos_available(&applier)),
            )
            .unwrap();
            match &r.session.status {
                SandboxStatus::MacosEnforced { mechanism, .. } => assert_eq!(mechanism, "Seatbelt"),
                other => panic!("{mode:?}: expected MacosEnforced, got {other:?}"),
            }
            assert!(r.session.notice().text.contains("macOS Seatbelt"));
            assert!(r.policy == SandboxPolicy::from_mode(mode, &r.session.scope));
            let mut cmd = tokio::process::Command::new("/bin/true");
            assert!(r.manager.apply(&mut cmd, &r.policy).await.is_ok());

            // (ii) no mechanism, (iii) a failed self-check: refused, every apply rejected.
            for macos in [
                MacosProbe::Unavailable {
                    reason: "no sandbox_init".into(),
                },
                MacosProbe::SelfCheckFailed {
                    reason: "canary write escaped".into(),
                },
            ] {
                let r =
                    resolve_sandbox(&config("auto"), &ws, mode, &macos_probe(dir.path(), macos))
                        .unwrap();
                assert!(
                    matches!(r.session.status, SandboxStatus::MacosRefused { .. }),
                    "{mode:?}: {:?}",
                    r.session.status
                );
                assert!(!r.session.status.is_enforced());
                assert_eq!(
                    r.manager.kind(),
                    crate::domain::models::sandbox::SandboxAdapterKind::MacosRefusal
                );
                for policy in [
                    r.policy.clone(),
                    SandboxPolicy::ReadOnly { network: false },
                    SandboxPolicy::from_mode(PermissionMode::Yolo, &r.session.scope),
                ] {
                    let mut cmd = tokio::process::Command::new("/bin/true");
                    assert!(
                        matches!(
                            r.manager.apply(&mut cmd, &policy).await,
                            Err(crate::domain::models::sandbox::SandboxError::Refused(_))
                        ),
                        "{mode:?} {policy:?}"
                    );
                }
                assert!(crate::domain::models::yolo_permitted(&r.session).is_err());
            }
        }
    }

    /// AC8: the dormant build (what `MacosProbe::detect` reports) keeps today's behaviour.
    #[test]
    fn a_dormant_macos_build_is_unchanged() {
        assert!(matches!(MacosProbe::detect(), MacosProbe::NotSupported));
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        for mode in MODES {
            let r = resolve_sandbox(
                &config("auto"),
                &ws,
                mode,
                &macos_probe(dir.path(), MacosProbe::NotSupported),
            )
            .unwrap();
            assert_eq!(
                r.session.status,
                SandboxStatus::NotSupported { os: "macos".into() }
            );
            assert_eq!(
                r.manager.kind(),
                crate::domain::models::sandbox::SandboxAdapterKind::NoOp
            );
            assert!(crate::domain::models::yolo_permitted(&r.session).is_ok());
            assert_eq!(
                r.session.status.notice().text,
                "Sandbox not available on macos: tool commands run without OS confinement."
            );
        }
    }

    /// AC4: `noop` still gives `Off`, and `landlock` on macOS is still an error, even when a
    /// feature-enabled mechanism is present.
    #[test]
    fn noop_and_landlock_adapters_ignore_the_macos_mechanism() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let applier = Arc::new(RecordingApplier::default());
        let p = macos_probe(dir.path(), macos_available(&applier));
        let off = resolve_sandbox(&config("noop"), &ws, PermissionMode::Normal, &p).unwrap();
        assert_eq!(off.session.status, SandboxStatus::Off);
        let err = resolve_sandbox(&config("landlock"), &ws, PermissionMode::Normal, &p)
            .expect_err("landlock does not exist on macOS");
        assert!(matches!(err, SandboxResolveError::LandlockRequired { .. }));
    }

    /// AC2/AC4: a bound the translator refuses (overlapping deny paths) becomes the
    /// refusal status at resolve, never a manager that would apply a wider profile.
    #[tokio::test]
    async fn an_untranslatable_macos_bound_refuses_at_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        let applier = Arc::new(RecordingApplier::default());
        let mut cfg = config("auto");
        cfg.sandbox.deny_read = vec![ws.join("sub"), ws.join("sub").join("file")];
        let r = resolve_sandbox(
            &cfg,
            &ws,
            PermissionMode::Normal,
            &macos_probe(dir.path(), macos_available(&applier)),
        )
        .unwrap();
        assert!(
            matches!(r.session.status, SandboxStatus::MacosRefused { .. }),
            "{:?}",
            r.session.status
        );
        let mut cmd = tokio::process::Command::new("/bin/true");
        assert!(r.manager.apply(&mut cmd, &r.policy).await.is_err());
        assert!(applier.profiles.lock().unwrap().is_empty());
    }

    /// AC7: doctor renders the one notice for the enforced and refusal statuses.
    #[tokio::test]
    async fn doctor_renders_the_macos_notice() {
        use crate::adapters::cli::doctor::HealthCheck as _;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let applier = Arc::new(RecordingApplier::default());
        for (macos, expect_ok) in [
            (macos_available(&applier), true),
            (
                MacosProbe::Unavailable {
                    reason: "none".into(),
                },
                false,
            ),
        ] {
            let check = doctor_sandbox_check(&config("auto"), &ws, &macos_probe(dir.path(), macos));
            let session = check.outcome.clone().unwrap();
            let result = check.run().await;
            let _ = &session;
            let expected: &[&str] = if expect_ok {
                &["macOS Seatbelt", "Only outbound TCP blocking is verified"]
            } else {
                &[
                    "Seatbelt",
                    "no Seatbelt confinement is active",
                    "tool commands will not run",
                    "outbound TCP blocking only",
                ]
            };
            for part in expected {
                assert!(result.message.contains(part), "{part}: {}", result.message);
            }
            assert!(!result.message.contains("Landlock"), "{}", result.message);
            assert_eq!(
                result.status == crate::adapters::cli::doctor::CheckStatus::Pass,
                expect_ok,
                "{:?}",
                result.status
            );
        }
    }

    /// AC6, TUI seam: `/mode yolo` under the macOS refusal status keeps the mode and shows
    /// the notice; under the enforced status it is applied.
    #[tokio::test]
    async fn macos_refusal_blocks_the_yolo_mode_switch_and_enforced_permits_it() {
        use crate::domain::ports::SecurityPort;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let applier = Arc::new(RecordingApplier::default());
        let security = crate::adapters::security_adapter::SecurityAdapter::new(ws.clone());
        let (bus, mut rx) = crate::infrastructure::runtime::event_bus::EventBus::new(8);

        let refused = resolve_sandbox(
            &config("auto"),
            &ws,
            PermissionMode::Normal,
            &macos_probe(
                dir.path(),
                MacosProbe::Unavailable {
                    reason: "none".into(),
                },
            ),
        )
        .unwrap();
        let cell = refused.policy_cell();
        let applied = apply_permission_mode(
            PermissionMode::Yolo,
            &security,
            &refused.session,
            &cell,
            &bus,
        )
        .await;
        assert!(!applied);
        assert_eq!(security.current_mode(), PermissionMode::Normal);
        match rx.try_recv() {
            Ok(crate::domain::events::AppEvent::SystemNotice { message, .. }) => {
                assert_eq!(message, refused.session.notice().text)
            }
            other => panic!("expected the sandbox notice, got {other:?}"),
        }

        let enforced = resolve_sandbox(
            &config("auto"),
            &ws,
            PermissionMode::Normal,
            &macos_probe(dir.path(), macos_available(&applier)),
        )
        .unwrap();
        let applied = apply_permission_mode(
            PermissionMode::Yolo,
            &security,
            &enforced.session,
            &cell,
            &bus,
        )
        .await;
        assert!(applied);
        assert_eq!(security.current_mode(), PermissionMode::Yolo);
    }
}
