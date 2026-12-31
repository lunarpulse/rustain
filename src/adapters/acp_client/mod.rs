//! The ACP **client** role (Story 24.5, ADR-24-5-01): Rustain drives an external ACP agent
//! as a governed team spoke while keeping every authority on its own side of the pipe.
//!
//! `rustain acp` (`crate::adapters::acp`) stays the *agent* an editor starts; this module is
//! the reverse direction and is reachable only through the team front door
//! (`/fanout` → wave dispatch → routed launch) for a spoke bound to an operator-registered
//! profile. Linux with an enforcing sandbox only: elsewhere the role is simply unavailable.

pub mod driver;
pub mod guard;
pub mod ingress;
pub mod launch;
pub mod registry;

pub mod broker;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::domain::models::sandbox::SandboxAdapterKind;
use crate::domain::ports::SandboxManager;

pub use registry::{AgentProfile, Grants, ProfileError};

/// Why an external spoke was refused admission. Nothing has run in any of these cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The profile is unknown, untrusted, invalid or names a paid route.
    Profile(ProfileError),
    /// No enforcing sandbox (the Landlock backend with the strict profile) is available: the
    /// peer is never started unconfined, whatever the permission mode.
    NoEnforcingSandbox,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Profile(error) => error.fmt(f),
            Self::NoEnforcingSandbox => {
                f.write_str("no enforcing sandbox is available for an external agent")
            }
        }
    }
}

/// A profile that passed validation, with the sandbox that will confine its process.
pub struct Admitted {
    pub profile: AgentProfile,
    pub sandbox: Arc<dyn SandboxManager>,
}

/// The operator's external-agent registration, bound to the host: where the file lives,
/// which paths no registration may name, the private scratch base and the sandbox of the
/// session whose limits a peer can never widen. Cheap to hold; every admission validates the
/// file again.
pub struct ExternalAgents {
    registry_path: PathBuf,
    guard_base: registry::TrustGuard,
    scratch_base: PathBuf,
    sandbox: Arc<arc_swap::ArcSwap<Arc<dyn SandboxManager>>>,
    terminals: Arc<broker::TerminalRegistry>,
    approval_wait: Duration,
    /// Peers actually started (after every admission step), and what each attempt ended as.
    started: std::sync::atomic::AtomicU64,
    reports: parking_lot::Mutex<std::collections::VecDeque<AttemptRecord>>,
    #[cfg(feature = "test-acp-fixture")]
    faults: parking_lot::Mutex<Faults>,
}

/// Host-side fault seams: they exist only in a build with the fixture feature.
#[cfg(feature = "test-acp-fixture")]
#[derive(Default)]
struct Faults {
    stop_failure: bool,
    group_present: bool,
    fail_preexec: bool,
    ceilings: Vec<std::sync::Weak<guard::TerminalCeilings>>,
    #[allow(clippy::type_complexity)]
    before_spawn: Option<Arc<dyn Fn(&str) + Send + Sync>>,
}

/// The most attempt records kept (the oldest is dropped).
const MAX_ATTEMPT_RECORDS: usize = 256;

/// How one attempt ended, as the host observed it: the deterministic counters the limit and
/// settlement witnesses read. Holds no peer text.
#[derive(Clone, Debug)]
pub struct AttemptRecord {
    pub agent_id: String,
    pub end: driver::AttemptEnd,
    pub ingress: ingress::IngressStats,
}

impl std::fmt::Debug for ExternalAgents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalAgents").finish_non_exhaustive()
    }
}

impl ExternalAgents {
    /// The registration of this host when the user has a file in `config_dir`; `None`
    /// otherwise: no file means no external agent. `protected` lists every path no
    /// registration may overlap (session store, data and configuration directories).
    pub fn load(
        config_dir: &Path,
        workspace: &Path,
        protected: Vec<PathBuf>,
        scratch_base: PathBuf,
        sandbox: Arc<arc_swap::ArcSwap<Arc<dyn SandboxManager>>>,
    ) -> Option<Arc<Self>> {
        // A relative configuration directory would resolve against the working directory,
        // which can be the workspace: never a trusted location.
        if !config_dir.is_absolute() || !scratch_base.is_absolute() {
            return None;
        }
        let registry_path = config_dir.join(registry::REGISTRY_FILE);
        std::fs::symlink_metadata(&registry_path).ok()?;
        let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
        let workspace = std::fs::canonicalize(workspace).ok()?;
        let mut guarded = vec![workspace.clone(), canonical(config_dir)];
        guarded.extend(protected.iter().map(|path| canonical(path)));
        Some(Arc::new(Self {
            registry_path,
            guard_base: registry::TrustGuard {
                workspace,
                protected: guarded,
                writable: Vec::new(),
            },
            scratch_base,
            sandbox,
            terminals: broker::TerminalRegistry::new(),
            approval_wait: broker::DEFAULT_APPROVAL_WAIT,
            started: std::sync::atomic::AtomicU64::new(0),
            reports: parking_lot::Mutex::new(std::collections::VecDeque::new()),
            #[cfg(feature = "test-acp-fixture")]
            faults: parking_lot::Mutex::new(Faults::default()),
        }))
    }

    /// Test seam: how long one operator decision may stay pending.
    #[doc(hidden)]
    #[must_use]
    pub fn with_approval_wait(mut self: Arc<Self>, wait: Duration) -> Arc<Self> {
        if let Some(this) = Arc::get_mut(&mut self) {
            this.approval_wait = wait;
        }
        self
    }

    /// Peers started so far: incremented only once a process exists.
    #[doc(hidden)]
    pub fn started_count(&self) -> u64 {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn note_started(&self) {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Every finished attempt, in order of ending.
    #[doc(hidden)]
    pub fn attempt_records(&self) -> Vec<AttemptRecord> {
        self.reports.lock().iter().cloned().collect()
    }

    pub(crate) fn note_attempt(&self, record: AttemptRecord) {
        let mut reports = self.reports.lock();
        if reports.len() >= MAX_ATTEMPT_RECORDS {
            reports.pop_front();
        }
        reports.push_back(record);
    }

    /// Fixture-only: make the next teardown report that the peer could not be proved gone.
    #[cfg(feature = "test-acp-fixture")]
    pub fn inject_stop_failure(&self, on: bool) {
        self.faults.lock().stop_failure = on;
    }

    /// Fixture-only: run `hook(agent id)` after launch setup, immediately before the spawn.
    #[cfg(feature = "test-acp-fixture")]
    pub fn on_before_spawn(&self, hook: Arc<dyn Fn(&str) + Send + Sync>) {
        self.faults.lock().before_spawn = Some(hook);
    }

    /// Fixture-only: make terminals report their process group as still present.
    #[cfg(feature = "test-acp-fixture")]
    pub fn inject_group_present(&self, on: bool) {
        self.faults.lock().group_present = on;
    }

    /// Fixture-only: the next launches fail their pre-exec restriction step.
    #[cfg(feature = "test-acp-fixture")]
    pub fn inject_preexec_failure(&self, on: bool) {
        self.faults.lock().fail_preexec = on;
    }

    #[cfg(feature = "test-acp-fixture")]
    pub(crate) fn launch_fault(&self) -> launch::LaunchFault {
        launch::LaunchFault {
            fail_preexec: self.faults.lock().fail_preexec,
        }
    }

    /// Fixture-only: remember an attempt's terminal ceilings so a test can count leftovers.
    #[cfg(feature = "test-acp-fixture")]
    pub(crate) fn track_ceilings(&self, ceilings: &Arc<guard::TerminalCeilings>) {
        self.faults.lock().ceilings.push(Arc::downgrade(ceilings));
    }

    /// Fixture-only: ceiling entries still waiting for a call, across every attempt.
    #[cfg(feature = "test-acp-fixture")]
    pub fn pending_ceiling_entries(&self) -> usize {
        self.faults
            .lock()
            .ceilings
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .map(|c| c.pending())
            .sum()
    }

    #[cfg(feature = "test-acp-fixture")]
    pub(crate) fn stop_failure(&self) -> bool {
        self.faults.lock().stop_failure
    }

    #[cfg(feature = "test-acp-fixture")]
    pub(crate) fn group_present(&self) -> bool {
        self.faults.lock().group_present
    }

    #[cfg(feature = "test-acp-fixture")]
    pub(crate) fn run_before_spawn(&self, agent: &str) {
        let hook = self.faults.lock().before_spawn.clone();
        if let Some(hook) = hook {
            hook(agent);
        }
    }

    pub fn terminals(&self) -> Arc<broker::TerminalRegistry> {
        Arc::clone(&self.terminals)
    }

    pub fn scratch_base(&self) -> &Path {
        &self.scratch_base
    }

    pub fn approval_wait(&self) -> Duration {
        self.approval_wait
    }

    /// Validate profile `name` now and require the sandbox to be an enforcing one. The
    /// reservation, capacity and every other admission step run only after this returns.
    pub async fn admit(&self, name: &str) -> Result<Admitted, Refusal> {
        let sandbox = Arc::clone(&*self.sandbox.load_full());
        if sandbox.kind() != SandboxAdapterKind::Landlock {
            return Err(Refusal::NoEnforcingSandbox);
        }
        let mut guard = self.guard_base.clone();
        // Roots the session's tools can write, as the sandbox actually holds them.
        let _ = sandbox.check_held_writable_roots(&mut |path, _| {
            guard.writable.push(path.to_path_buf());
            Ok(())
        });
        let (path, name) = (self.registry_path.clone(), name.to_owned());
        let profile =
            tokio::task::spawn_blocking(move || registry::load_profile(&path, &guard, &name))
                .await
                .map_err(|_| Refusal::Profile(ProfileError::Invalid))?
                .map_err(Refusal::Profile)?;
        Ok(Admitted { profile, sandbox })
    }
}
