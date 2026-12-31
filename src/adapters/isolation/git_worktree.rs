//! Story 23.7 (AC1–4): one linked Git worktree per child.
//!
//! Unlike the scratch copy, a worktree checkout shares an object store with its
//! siblings but has its own branch, index and registered administrative record.
//! The store is **runtime-managed and outside every child write grant**: a run
//! owns `<managed_root>/run-<id>/` holding `repo.git` (a bare repository seeded
//! from the pinned commit of the user's repository, never a branch published
//! into it), the per-attempt checkouts under `checkouts/`, an exclusively
//! `flock`ed `owner.lock` and a private `intent.json`. A run is published
//! atomically: it is built under `pending-<id>` and renamed to `run-<id>` only
//! once its lock is held and its intent (naming the run and the directory's own
//! `(dev, ino)`) is written.
//!
//! Trust model (R2 review surface):
//! * Only `checkouts/<attempt>` is ever granted to a child. The store, the
//!   per-checkout admin record, sibling checkouts and the lock/intent files sit
//!   outside that grant.
//! * Inspecting the user's repository (`status`, `ls-files`, the seeding
//!   `fetch`) runs the trusted Git **under the session sandbox**: read-only and
//!   network-denied for inspection, writable only to the new run directory for
//!   the fetch. Without an enforcing sandbox the launch is refused, so no
//!   repository-selected filter or helper ever runs with host authority.
//! * The `.git` file inside a checkout is an untrusted pointer. Every trusted
//!   Git command names the admin directory and the work tree explicitly
//!   (`--git-dir`/`--work-tree`); capture refuses a pointer that no longer holds
//!   its recorded content.
//! * Git is a fixed absolute executable with a cleared environment and a minimal
//!   explicit one (so its subprocesses see no ambient credentials or `GIT_*`
//!   injection), no hooks/fsmonitor/attributes/excludes/system/global config.
//! * Git output is never surfaced: errors carry an operation name and exit
//!   status only, and stdout is read through a byte limit.
//! * Cleanup removes only records this runtime created and still holds. Crash
//!   recovery removes a run directory only when its lock can be taken **and** its
//!   intent names that exact run and directory identity; empty, unidentified or
//!   copied-marker entries are preserved and reported.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::domain::clock::{Clock, SystemClock};
use crate::domain::models::sandbox::SandboxAdapterKind;
use crate::domain::models::{
    IsolationError, IsolationHandle, ProvisioningTier, SandboxPolicy, UnifiedDiff,
};
use crate::domain::ports::{IsolationProvider, SandboxManager};

const RUN_PREFIX: &str = "run-";
const PENDING_PREFIX: &str = "pending-";
const LOCK_FILE: &str = "owner.lock";
const INTENT_FILE: &str = "intent.json";
const STORE_DIR: &str = "repo.git";
const CHECKOUTS_DIR: &str = "checkouts";
/// One file per attempt whose checkout is not yet released; written before the
/// checkout exists, removed only when it is released.
const STATE_DIR: &str = "state";
const BASE_REF: &str = "refs/rustain/base";
const BRANCH_PREFIX: &str = "rustain/";
/// First line of a worktree patch: the branch it was cut for.
pub const TARGET_REF_HEADER: &str = "# rustain-target-ref: ";
const DEV_NULL: &str = "/dev/null";
/// Largest Git output (a patch included) read into memory; more fails the
/// operation instead of truncating.
/// Longest a single Git operation may run before it is killed.
const GIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
const MAX_GIT_OUTPUT: usize = 32 * 1024 * 1024;
const NAME_ALPHABET: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];
const GIT_CANDIDATES: [&str; 4] = [
    "/usr/bin/git",
    "/bin/git",
    "/usr/local/bin/git",
    "/opt/homebrew/bin/git",
];

tokio::task_local! {
    /// The run a launch belongs to (the wave coordinator): siblings launched
    /// under the same scope share one pinned store. The runner sets it around
    /// `IsolationProvider::start`; absent, every start gets its own run.
    pub static RUN_SCOPE: String;
}

static GIT_PROGRAM: LazyLock<PathBuf> = LazyLock::new(|| {
    GIT_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(GIT_CANDIDATES[0]))
});

/// What a recovery pass did. Counts and paths only.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReapReport {
    /// Run directories removed: no live owner and positively identified.
    pub removed: Vec<PathBuf>,
    /// Run directories whose owner still holds the lock.
    pub preserved_live: usize,
    /// Entries that could not be positively identified; left untouched.
    pub ambiguous: Vec<PathBuf>,
    /// Identified dead runs that still hold an unreleased checkout (a capture
    /// nobody confirmed): preserved for the owner, never deleted.
    pub quarantined: Vec<PathBuf>,
}

#[derive(Clone)]
enum Inspector {
    /// Inspection and seeding run under this manager (Landlock only).
    Sandboxed(Arc<dyn SandboxManager>),
    /// Unit tests on hosts without a usable sandbox.
    #[cfg(test)]
    Unconfined,
}

#[derive(Clone)]
struct Checkout {
    run: String,
    name: String,
    admin: PathBuf,
    branch: String,
    base_oid: String,
    identity: (u64, u64),
    /// Content of the checkout's `.git` pointer as Git wrote it.
    pointer: Vec<u8>,
    /// The source branch (`refs/heads/..`) the run was pinned from, or `None`
    /// for a detached HEAD: written into the patch so an apply refuses a
    /// different current branch.
    target_ref: Option<String>,
}

struct Run {
    dir: PathBuf,
    store: PathBuf,
    source: PathBuf,
    base_oid: String,
    target_ref: Option<String>,
    live: usize,
    _lock: OwnerLock,
}

#[derive(Default)]
struct State {
    runs: HashMap<String, Run>,
    /// Scope (wave coordinator) → run id.
    scopes: HashMap<String, String>,
    checkouts: HashMap<PathBuf, Checkout>,
    /// The managed root as first allocated into: its canonical path and
    /// `(dev, ino)`. A root later retargeted (symlink swap) no longer matches.
    managed: Option<(PathBuf, (u64, u64))>,
}

/// The `Git worktree` isolation backend.
#[derive(Clone)]
pub struct GitWorktreeIsolationProvider {
    clock: Arc<dyn Clock>,
    managed_root: PathBuf,
    inspector: Inspector,
    state: Arc<Mutex<State>>,
    recovered: Arc<AtomicBool>,
}

impl GitWorktreeIsolationProvider {
    /// Source inspection and seeding run under `manager`, which must be an
    /// enforcing (Landlock) sandbox; with any other, `start` refuses.
    pub fn with_sandbox(managed_root: PathBuf, manager: Arc<dyn SandboxManager>) -> Self {
        Self::build(managed_root, Inspector::Sandboxed(manager))
    }

    #[cfg(test)]
    pub(crate) fn new(managed_root: PathBuf) -> Self {
        Self::build(managed_root, Inspector::Unconfined)
    }

    fn build(managed_root: PathBuf, inspector: Inspector) -> Self {
        Self {
            clock: Arc::new(SystemClock::default()),
            managed_root,
            inspector,
            state: Arc::new(Mutex::new(State::default())),
            recovered: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The protected root holding every store and checkout. Child write grants
    /// must exclude all of it except their own checkout.
    pub fn managed_root(&self) -> &Path {
        &self.managed_root
    }

    /// Remove runs whose owner is dead; preserve and report everything else.
    /// Idempotent: a second pass finds nothing more to remove.
    pub async fn recover(&self) -> Result<ReapReport, IsolationError> {
        let root = self.managed_root.clone();
        let pinned = self.state.lock().await.managed.clone();
        tokio::task::spawn_blocking(move || {
            // A root retargeted since it was first used is not the one this
            // runtime allocated into: recover nothing from it.
            if let Some((canonical, identity)) = pinned
                && (std::fs::canonicalize(&root).ok().as_deref() != Some(canonical.as_path())
                    || file_identity(&canonical).ok() != Some(identity))
            {
                return ReapReport {
                    ambiguous: vec![root],
                    ..ReapReport::default()
                };
            }
            reap_dead_runs(&root)
        })
        .await
        .map_err(|_| IsolationError::FailClosed {
            reason: "worktree recovery task failed".to_string(),
        })
    }

    async fn ensure_recovered(&self) {
        if self.recovered.swap(true, Ordering::AcqRel) {
            return;
        }
        match self.recover().await {
            Ok(report) => {
                if !report.ambiguous.is_empty() || !report.quarantined.is_empty() {
                    tracing::warn!(
                        ambiguous = report.ambiguous.len(),
                        quarantined = report.quarantined.len(),
                        "worktree recovery preserved entries it could not release"
                    );
                }
            }
            Err(_) => {
                tracing::warn!("worktree recovery pass failed");
                self.recovered.store(false, Ordering::Release);
            }
        }
    }

    fn now_ms(&self) -> Result<u64, IsolationError> {
        u64::try_from(self.clock.wall_now_ms()).map_err(|_| IsolationError::FailClosed {
            reason: "wall clock reported a pre-epoch time".to_string(),
        })
    }

    /// Whether source inspection can be confined by an enforcing sandbox.
    fn enforcing(&self) -> bool {
        match &self.inspector {
            Inspector::Sandboxed(manager) => manager.kind() == SandboxAdapterKind::Landlock,
            #[cfg(test)]
            Inspector::Unconfined => true,
        }
    }

    /// Confine `cmd` (a Git command that reads the user's repository). With no
    /// `write_root` the command is read-only and network-denied; with one it may
    /// write only there. Refuses unless an enforcing sandbox is bound.
    async fn confine(
        &self,
        cmd: &mut Command,
        write_root: Option<&Path>,
    ) -> Result<(), IsolationError> {
        match &self.inspector {
            #[cfg(test)]
            Inspector::Unconfined => Ok(()),
            Inspector::Sandboxed(manager) => {
                if manager.kind() != SandboxAdapterKind::Landlock {
                    return Err(refuse(
                        "a worktree child needs an enforcing sandbox to inspect the repository",
                    ));
                }
                // Git always opens /dev/null read-write at startup
                // (sanitize_stdfds), so that one device file is the only write
                // grant inspection gets; seeding adds its run directory. Both
                // go through the same held-descriptor mechanism as the session
                // sandbox's device files.
                let mut roots = vec![PathBuf::from(DEV_NULL)];
                if let Some(root) = write_root {
                    roots.push(root.to_path_buf());
                }
                let scoped = manager.for_child(&roots, write_root).map_err(|error| {
                    refuse(&format!("the git sandbox could not be built: {error}"))
                })?;
                let policy = SandboxPolicy::WorkspaceWrite {
                    writable_roots: roots,
                    read_only_paths: Vec::new(),
                    network: false,
                };
                let manager = scoped;
                manager.apply(cmd, &policy).await.map_err(|error| {
                    refuse(&format!(
                        "the repository inspection could not be confined: {error}"
                    ))
                })?;
                // Landlock covers TCP only (ABI 4+): a repository-selected helper
                // must not reach any other socket either, so the filter denying
                // every non-AF_UNIX socket is mandatory, not best effort.
                crate::adapters::sandbox::deny_network(cmd).map_err(|error| {
                    refuse(&format!(
                        "network denial for git could not be enforced: {error}"
                    ))
                })
            }
        }
    }

    async fn inspect(
        &self,
        op: &'static str,
        source: &Path,
        args: &[&str],
    ) -> Result<Vec<u8>, IsolationError> {
        let mut cmd = admin_git(source);
        cmd.env("GIT_OPTIONAL_LOCKS", "0")
            .arg("-C")
            .arg(source)
            .args(args);
        self.confine(&mut cmd, None).await?;
        git_run(op, &mut cmd).await
    }

    /// Verify the source is a clean, born repository root and return its HEAD.
    async fn verify_source(
        &self,
        source: &Path,
    ) -> Result<(String, Option<String>), IsolationError> {
        if !self.enforcing() {
            return Err(refuse(
                "a worktree child needs an enforcing sandbox to inspect the repository",
            ));
        }
        let toplevel = self
            .inspect(
                "rev-parse toplevel",
                source,
                &["rev-parse", "--show-toplevel"],
            )
            .await
            .map_err(|error| refuse(&format!("the workspace is not a Git repository ({error})")))?;
        let toplevel = PathBuf::from(String::from_utf8_lossy(&toplevel).trim());
        let toplevel = std::fs::canonicalize(&toplevel).unwrap_or(toplevel);
        if toplevel != source {
            return Err(refuse(
                "the workspace is not the root of its Git repository",
            ));
        }
        let head = self
            .inspect(
                "rev-parse head",
                source,
                &["rev-parse", "--verify", "HEAD^{commit}"],
            )
            .await
            .map_err(|error| {
                refuse(&format!(
                    "the repository has no commit to branch from (unborn HEAD) ({error})"
                ))
            })?;
        let head = String::from_utf8_lossy(&head).trim().to_string();
        let status = self
            .inspect(
                "status",
                source,
                &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            )
            .await?;
        if !status.is_empty() {
            return Err(refuse(
                "the workspace has uncommitted changes that a worktree checkout cannot carry; commit or stash them first",
            ));
        }
        // An index entry flagged assume-unchanged (lowercase tag) or
        // skip-worktree (`S`) hides local edits from `status`.
        let tags = self
            .inspect("ls-files tags", source, &["ls-files", "-v", "-z"])
            .await?;
        if tags.split(|b| *b == 0).any(|entry| {
            entry
                .first()
                .is_some_and(|tag| tag.is_ascii_lowercase() || *tag == b'S')
        }) {
            return Err(refuse(
                "the index marks files assume-unchanged or skip-worktree, so their edits cannot be verified",
            ));
        }
        // A gitlink (submodule) is not carried by the seed (no recursion) and
        // not captured back, so such a baseline is refused up front.
        let stages = self
            .inspect("ls-files stage", source, &["ls-files", "-s", "-z"])
            .await?;
        if stages
            .split(|b| *b == 0)
            .any(|entry| entry.starts_with(b"160000 "))
        {
            return Err(refuse(
                "the repository contains gitlinks (submodules), which a worktree checkout does not carry",
            ));
        }
        // The branch the patch is meant for (absent: a detached HEAD).
        let target = self
            .inspect("symbolic-ref", source, &["symbolic-ref", "-q", "HEAD"])
            .await
            .ok()
            .map(|out| String::from_utf8_lossy(&out).trim().to_string())
            .filter(|name| name.starts_with("refs/heads/"));
        Ok((head, target))
    }

    /// Allocate a run (published atomically), record intent, then seed the store.
    async fn create_run(
        &self,
        state: &mut State,
        scope: Option<&str>,
        source: &Path,
        oid: &str,
        target_ref: Option<String>,
    ) -> Result<String, IsolationError> {
        let run_id = opaque_name();
        let root = self.managed_root.clone();
        let (id, src, oid_owned, now) = (
            run_id.clone(),
            source.to_string_lossy().into_owned(),
            oid.to_string(),
            self.now_ms()?,
        );
        let (dir, lock) =
            tokio::task::spawn_blocking(move || create_run_dir(&root, &id, &src, &oid_owned, now))
                .await
                .map_err(|_| IsolationError::FailClosed {
                    reason: "worktree run allocation task failed".to_string(),
                })??;
        // The managed root is pinned by identity at its first allocation: a
        // root symlink retargeted afterwards refuses instead of being followed.
        let root_identity = dir.parent().and_then(|root| {
            file_identity(root)
                .ok()
                .map(|identity| (root.to_path_buf(), identity))
        });
        let pinned_ok = match (&state.managed, &root_identity) {
            (Some(pinned), Some(current)) => pinned == current,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        if !pinned_ok {
            let _ = remove_tree(&dir).await;
            return Err(IsolationError::FailClosed {
                reason: "the managed worktree root changed identity since it was first used"
                    .to_string(),
            });
        }
        state.managed = root_identity;
        let store = dir.join(STORE_DIR);
        if let Err(error) = self.seed_store(&dir, &store, source, oid).await {
            let _ = remove_tree(&dir).await;
            return Err(error);
        }
        state.runs.insert(
            run_id.clone(),
            Run {
                dir,
                store,
                source: source.to_path_buf(),
                base_oid: oid.to_string(),
                target_ref,
                live: 0,
                _lock: lock,
            },
        );
        if let Some(scope) = scope {
            state.scopes.insert(scope.to_string(), run_id.clone());
        }
        Ok(run_id)
    }

    async fn seed_store(
        &self,
        dir: &Path,
        store: &Path,
        source: &Path,
        oid: &str,
    ) -> Result<(), IsolationError> {
        git_run(
            "init",
            admin_git(dir)
                .args(["init", "--bare", "--quiet", "--template="])
                .arg(store),
        )
        .await?;
        // The fetch reads the user's repository (upload-pack runs in it), so it
        // runs confined: it may write only the new run directory.
        let mut fetch = store_git(dir, store);
        fetch
            .args(["fetch", "--quiet", "--no-tags", "--no-recurse-submodules"])
            .arg(source)
            .arg(format!("+HEAD:{BASE_REF}"));
        self.confine(&mut fetch, Some(dir)).await?;
        git_run("fetch", &mut fetch).await?;
        let fetched = git_run(
            "rev-parse base",
            store_git(dir, store).args(["rev-parse", "--verify", BASE_REF]),
        )
        .await?;
        if String::from_utf8_lossy(&fetched).trim() != oid {
            return Err(refuse(
                "the repository HEAD moved while the baseline was being pinned",
            ));
        }
        Ok(())
    }

    /// Add the linked checkout for one attempt and verify what Git built.
    async fn add_checkout(
        &self,
        state: &State,
        run_id: &str,
        base_oid: &str,
    ) -> Result<(PathBuf, Checkout), IsolationError> {
        let run = state
            .runs
            .get(run_id)
            .ok_or_else(|| IsolationError::FailClosed {
                reason: "worktree run is not registered".to_string(),
            })?;
        let (dir, store) = (run.dir.clone(), run.store.clone());
        let target_ref = run.target_ref.clone();
        let name = opaque_name();
        let branch = format!("{BRANCH_PREFIX}{name}");
        let checkouts = dir.join(CHECKOUTS_DIR);
        let checkout = checkouts.join(&name);
        {
            // Disposition first: the attempt is recorded as unreleased before
            // its checkout exists, so a crash at any later point can never leave
            // an unrecorded checkout that recovery would treat as disposable.
            let (checkouts, state_dir, state_file) = (
                checkouts.clone(),
                dir.join(STATE_DIR),
                dir.join(STATE_DIR).join(&name),
            );
            tokio::task::spawn_blocking(move || {
                create_private_dir(&state_dir)?;
                std::fs::write(&state_file, "unreleased\n")?;
                create_private_dir(&checkouts)
            })
            .await
            .map_err(|_| IsolationError::FailClosed {
                reason: "checkout directory task failed".to_string(),
            })?
            .map_err(|_| IsolationError::FailClosed {
                reason: "cannot record or create the checkout".to_string(),
            })?;
        }
        let added = git_run(
            "worktree add",
            store_git(&dir, &store)
                .args(["worktree", "add", "--quiet", "-b"])
                .arg(&branch)
                .arg(&checkout)
                .arg(base_oid),
        )
        .await;
        let admin = store.join("worktrees").join(&name);
        let verified = match added {
            Ok(_) => verify_checkout(&dir, &store, &admin, &checkout, &branch, base_oid).await,
            Err(error) => Err(error),
        };
        let (identity, pointer) = match verified {
            Ok(verified) => verified,
            Err(error) => {
                undo_checkout(&dir, &store, &checkout, &branch).await;
                let _ = std::fs::remove_file(dir.join(STATE_DIR).join(&name));
                return Err(error);
            }
        };
        let canonical = std::fs::canonicalize(&checkout).map_err(|source| {
            IsolationError::CanonicalizeRoot {
                path: checkout.clone(),
                source,
            }
        })?;
        Ok((
            canonical,
            Checkout {
                run: run_id.to_string(),
                name,
                admin,
                branch,
                base_oid: base_oid.to_string(),
                identity,
                pointer,
                target_ref,
            },
        ))
    }
}

#[async_trait]
impl IsolationProvider for GitWorktreeIsolationProvider {
    async fn start(&self, lower: &Path) -> Result<IsolationHandle, IsolationError> {
        self.ensure_recovered().await;
        let created_at_ms = self.now_ms()?;
        let lower =
            std::fs::canonicalize(lower).map_err(|source| IsolationError::CanonicalizeRoot {
                path: lower.to_path_buf(),
                source,
            })?;
        let scope = RUN_SCOPE.try_with(Clone::clone).ok();
        let mut state = self.state.lock().await;
        let parent = state.checkouts.get(&lower).cloned();
        let (run_id, base_oid, created_run) = match parent {
            // A nested child starts from its immediate parent's agreed
            // baseline in that parent's run, found by the identity recorded at
            // provisioning, never by reading the parent's `.git` pointer.
            Some(parent) => {
                match file_identity(&lower) {
                    Ok(identity) if identity == parent.identity => {}
                    _ => {
                        return Err(refuse(
                            "the parent checkout was replaced since it was provisioned",
                        ));
                    }
                }
                (parent.run, parent.base_oid, false)
            }
            None => {
                // Siblings of one run (same scope, same source) share its
                // pinned store and baseline; anything else pins afresh.
                let shared = scope
                    .as_ref()
                    .and_then(|scope| state.scopes.get(scope))
                    .and_then(|id| state.runs.get(id).map(|run| (id, run)))
                    .filter(|(_, run)| run.source == lower)
                    .map(|(id, run)| (id.clone(), run.base_oid.clone()));
                match shared {
                    Some((id, oid)) => (id, oid, false),
                    None => {
                        let (oid, target_ref) = self.verify_source(&lower).await?;
                        let id = self
                            .create_run(&mut state, scope.as_deref(), &lower, &oid, target_ref)
                            .await?;
                        (id, oid, true)
                    }
                }
            }
        };
        let (canonical, record) = match self.add_checkout(&state, &run_id, &base_oid).await {
            Ok(added) => added,
            Err(error) => {
                if created_run && let Some(run) = state.runs.remove(&run_id) {
                    state.scopes.retain(|_, id| *id != run_id);
                    let _ = remove_tree(&run.dir).await;
                }
                return Err(error);
            }
        };
        if let Some(run) = state.runs.get_mut(&run_id) {
            run.live += 1;
        }
        state.checkouts.insert(canonical.clone(), record);
        tracing::info!("git worktree isolation active");
        Ok(IsolationHandle::managed(
            canonical.clone(),
            canonical,
            ProvisioningTier::GitWorktree,
            created_at_ms,
        ))
    }

    async fn diff(&self, h: &IsolationHandle) -> Result<UnifiedDiff, IsolationError> {
        let record = {
            let state = self.state.lock().await;
            state.checkouts.get(h.canonical_root()).cloned()
        }
        .ok_or_else(|| IsolationError::FailClosed {
            reason: "checkout is not registered with this runtime".to_string(),
        })?;
        let checkout = h.canonical_root();
        if file_identity(checkout).ok() != Some(record.identity) {
            return Err(IsolationError::FailClosed {
                reason: "the checkout was replaced after provisioning".to_string(),
            });
        }
        if read_pointer(checkout).ok().as_deref() != Some(record.pointer.as_slice()) {
            return Err(IsolationError::FailClosed {
                reason: "the checkout's .git pointer was modified".to_string(),
            });
        }
        let tree = |sub: &[&str]| {
            let mut cmd = admin_git(checkout);
            cmd.arg("--git-dir")
                .arg(&record.admin)
                .arg("--work-tree")
                .arg(checkout)
                .args(sub);
            cmd
        };
        // Git never stages a `.git` entry, so a nested one (a copied repository,
        // a stray admin directory) would vanish from the patch and then from
        // disk: look for it BEFORE staging and keep the checkout if present.
        let scan_root = checkout.to_path_buf();
        let nested = tokio::task::spawn_blocking(move || contains_nested_admin(&scan_root))
            .await
            .unwrap_or(true);
        if nested {
            return Err(IsolationError::FailClosed {
                reason:
                    "the checkout holds a nested administrative path (.git: an embedded repository or gitlink) that a patch cannot carry"
                        .to_string(),
            });
        }
        // Stage through the admin record's own index: new, changed and deleted
        // files all enter, compared against the immutable start commit.
        git_run("add", &mut tree(&["add", "-A"])).await?;
        // Raw metadata decides representability (modes and paths), never hunk
        // text: `:<old mode> <new mode> <old sha> <new sha> <status>` NUL path NUL.
        let raw = git_run(
            "diff raw",
            &mut tree(&[
                "diff",
                "--cached",
                "--raw",
                "-z",
                "--no-renames",
                "--no-abbrev",
                record.base_oid.as_str(),
            ]),
        )
        .await?;
        if let Some(reason) = unsupported_raw_entry(&raw) {
            return Err(IsolationError::FailClosed {
                reason: format!("the change cannot be represented as a reviewable patch: {reason}"),
            });
        }
        let patch = git_run(
            "diff",
            &mut tree(&[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                record.base_oid.as_str(),
            ]),
        )
        .await?;
        let patch = String::from_utf8(patch).map_err(|_| IsolationError::FailClosed {
            reason: "git diff output was not valid UTF-8".to_string(),
        })?;
        if patch
            .lines()
            .any(|line| line.starts_with("Binary files ") || line.starts_with("GIT binary patch"))
        {
            return Err(IsolationError::FailClosed {
                reason: "the change cannot be represented as a reviewable patch: binary content"
                    .to_string(),
            });
        }
        // A fresh checkout holds no ignored file, so any ignored file now is
        // child output the patch cannot carry, whatever else changed: releasing
        // the checkout would delete it. Retain rather than export ignored bytes.
        let ignored = git_run(
            "ls-files ignored",
            &mut tree(&[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ]),
        )
        .await?;
        if !ignored.is_empty() {
            return Err(IsolationError::FailClosed {
                reason: "the child left ignored output, which a patch cannot carry".to_string(),
            });
        }
        // The patch names the branch it was cut for (`git apply` ignores text
        // before the first diff); an apply refuses another current branch. An
        // empty patch stays empty: it is a discard, not a change.
        let patch = if patch.is_empty() {
            patch
        } else {
            format!(
                "{TARGET_REF_HEADER}{}\n{patch}",
                record.target_ref.as_deref().unwrap_or("detached")
            )
        };
        Ok(UnifiedDiff::new(h.backend(), patch))
    }

    async fn close_scope(&self, scope: &str) {
        let mut state = self.state.lock().await;
        let Some(id) = state.scopes.remove(scope) else {
            return;
        };
        // With live checkouts the run stays; it is removed by the last stop,
        // now that no scope holds it.
        let idle_dir = state
            .runs
            .get(&id)
            .filter(|run| run.live == 0)
            .map(|run| run.dir.clone());
        if let Some(dir) = idle_dir
            && remove_tree(&dir).await.is_ok()
        {
            state.runs.remove(&id);
        }
    }

    async fn stop(&self, h: IsolationHandle) -> Result<(), IsolationError> {
        let canonical =
            h.path()
                .canonicalize()
                .map_err(|source| IsolationError::CanonicalizeRoot {
                    path: h.path().to_path_buf(),
                    source,
                })?;
        if canonical != h.canonical_root() {
            return Err(IsolationError::TeardownRefused {
                reason: "checkout canonical root changed since provisioning".to_string(),
            });
        }
        let mut state = self.state.lock().await;
        let record = state
            .checkouts
            .get(h.canonical_root())
            .cloned()
            .ok_or_else(|| IsolationError::TeardownRefused {
                reason: "checkout is not registered with this runtime".to_string(),
            })?;
        if file_identity(h.canonical_root()).ok() != Some(record.identity) {
            return Err(IsolationError::TeardownRefused {
                reason: "the checkout was replaced after provisioning; it is preserved".to_string(),
            });
        }
        let (dir, store) = match state.runs.get(&record.run) {
            Some(run) => (run.dir.clone(), run.store.clone()),
            None => {
                return Err(IsolationError::TeardownRefused {
                    reason: "the run owning this checkout is not registered".to_string(),
                });
            }
        };
        remove_checkout(
            &dir,
            &store,
            &record.admin,
            h.canonical_root(),
            &record.branch,
            &record.base_oid,
        )
        .await?;
        // Released: only now does the attempt stop being a quarantine reason.
        let _ = std::fs::remove_file(dir.join(STATE_DIR).join(&record.name));
        state.checkouts.remove(h.canonical_root());
        let scoped = state.scopes.values().any(|id| *id == record.run);
        let last = match state.runs.get_mut(&record.run) {
            Some(run) => {
                run.live = run.live.saturating_sub(1);
                run.live == 0
            }
            None => false,
        };
        // A scoped run keeps its pinned store and baseline until its scope is
        // closed explicitly (`close_scope`), not when the last live sibling
        // happens to finish.
        if last && !scoped {
            // A failed final removal is reported (the run stays registered and
            // recoverable), never announced as a clean stop.
            remove_tree(&dir).await?;
            state.runs.remove(&record.run);
            state.scopes.retain(|_, id| *id != record.run);
        }
        drop(state);
        tracing::debug!(attempt = %record.name, "git worktree isolation stopped");
        h.mark_stopped();
        Ok(())
    }
}

fn refuse(reason: &str) -> IsolationError {
    IsolationError::FailClosed {
        reason: format!("unsupported worktree baseline: {reason}"),
    }
}

fn opaque_name() -> String {
    nanoid::nanoid!(16, &NAME_ALPHABET)
}

/// `Some(reason)` for a raw diff entry Git cannot reproduce as a text patch: a
/// gitlink mode or a path with a `.git` component. `raw` is
/// `:<old mode> <new mode> <old sha> <new sha> <status>` NUL `<path>` NUL ….
fn unsupported_raw_entry(raw: &[u8]) -> Option<&'static str> {
    let mut tokens = raw.split(|b| *b == 0).filter(|token| !token.is_empty());
    while let Some(meta) = tokens.next() {
        let path = tokens.next().unwrap_or_default();
        let mut fields = meta.split(|b| *b == b' ');
        let old = fields.next().unwrap_or_default();
        let new = fields.next().unwrap_or_default();
        if old.ends_with(b"160000") || new == b"160000" {
            return Some("a gitlink entry");
        }
        if path
            .split(|b| *b == b'/')
            .any(|part| part.eq_ignore_ascii_case(b".git"))
        {
            return Some("an administrative path");
        }
    }
    None
}

/// True when anything named `.git` exists below the checkout root (the root's
/// own pointer excluded), or the tree cannot be read completely.
fn contains_nested_admin(root: &Path) -> bool {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return true;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            if entry
                .file_name()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(b".git")
            {
                if dir == root {
                    continue;
                }
                return true;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(entry.path()),
                Ok(_) => {}
                Err(_) => return true,
            }
        }
    }
    false
}

/// A trusted Git invocation: a fixed absolute executable with a cleared
/// environment and a minimal explicit one (its subprocesses inherit nothing
/// ambient), no hooks/fsmonitor/attributes/excludes, no system or global
/// configuration, no prompts, in its own session and killed if dropped.
fn admin_git(cwd: &Path) -> Command {
    let mut cmd = Command::new(&*GIT_PROGRAM);
    cmd.args(super::HARDENED_GIT).args([
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "core.excludesFile=/dev/null",
        "-c",
        "gc.auto=0",
        "-c",
        "protocol.ext.allow=never",
    ]);
    cmd.current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    crate::adapters::child_env::new_session(&mut cmd);
    cmd
}

/// A trusted Git command against the run's store (no work tree).
fn store_git(dir: &Path, store: &Path) -> Command {
    let mut cmd = admin_git(dir);
    cmd.arg("--git-dir").arg(store);
    cmd
}

fn git_failed(op: &'static str, detail: String) -> IsolationError {
    IsolationError::GitFailed {
        cmd: op,
        cwd: PathBuf::new(),
        stderr: detail,
    }
}

/// Run Git and return its stdout, read through [`MAX_GIT_OUTPUT`]. Stderr is
/// discarded: a failure is the operation name and exit status, never content.
async fn git_run(op: &'static str, cmd: &mut Command) -> Result<Vec<u8>, IsolationError> {
    use tokio::io::AsyncReadExt as _;

    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|_| git_failed(op, "could not start (output withheld)".to_string()))?;
    // Git runs in its own session (its pid is the process group id): on every
    // exit path, cancellation and timeout included, the whole group is killed so
    // no helper outlives the operation.
    let group = GroupKill(child.id());
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill().await;
        return Err(git_failed(op, "no output pipe".to_string()));
    };
    // Stderr is read only to be classified into a fixed label; its text is
    // dropped here and never stored, logged or returned.
    let mut stderr_task = tokio::spawn(async move {
        let mut head = Vec::new();
        let _ = (&mut stderr).take(16 * 1024).read_to_end(&mut head).await;
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        classify_git_stderr(&head)
    });
    let run = async {
        let mut out = Vec::new();
        let read = stdout
            .take(MAX_GIT_OUTPUT as u64 + 1)
            .read_to_end(&mut out)
            .await;
        if read.is_err() || out.len() > MAX_GIT_OUTPUT {
            return Err(git_failed(
                op,
                "output unreadable or over the capture limit".to_string(),
            ));
        }
        let status = child
            .wait()
            .await
            .map_err(|_| git_failed(op, "could not be awaited".to_string()))?;
        // Git is done: end its whole group NOW so no helper keeps a pipe open,
        // then drain stderr, all inside the same deadline.
        group.kill();
        let label = (&mut stderr_task).await.unwrap_or("unclassified");
        Ok((out, status, label))
    };
    let (out, status, label) = match tokio::time::timeout(GIT_DEADLINE, run).await {
        Ok(Ok(finished)) => finished,
        Ok(Err(error)) => {
            stderr_task.abort();
            return Err(error);
        }
        Err(_) => {
            stderr_task.abort();
            return Err(git_failed(
                op,
                "timed out; process group killed".to_string(),
            ));
        }
    };
    if status.success() {
        Ok(out)
    } else {
        let code = status
            .code()
            .map_or_else(|| "signal".to_string(), |code| code.to_string());
        Err(git_failed(
            op,
            format!("exit status {code}, cause {label} (output withheld)"),
        ))
    }
}

/// Kills the process group led by a Git child when dropped.
struct GroupKill(Option<u32>);

impl GroupKill {
    fn kill(&self) {
        #[cfg(unix)]
        {
            if let Some(pid) = self.0.and_then(|pid| i32::try_from(pid).ok()) {
                // SAFETY: signalling a process group has no memory effects; a
                // group that no longer exists simply yields ESRCH.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        #[cfg(not(unix))]
        let _ = self.0;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A fixed label for what Git's stderr says, chosen by substring match and
/// never carrying any of its text. `unsafe-ownership` is Git's `safe.directory`
/// check (the directory is owned by another user, or an overlay/container
/// presents a different owner): it is reported, not disabled.
fn classify_git_stderr(stderr: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let has = |needle: &str| text.contains(needle);
    if has("dubious ownership") || has("safe.directory") {
        "unsafe-ownership"
    } else if has("not a git repository") {
        "not-a-repository"
    } else if has("cannot change to") || has("cannot chdir") {
        "cannot-chdir"
    } else if has("permission denied") || has("operation not permitted") {
        "permission-denied"
    } else if has("unable to access") || has("could not open") {
        "access-failed"
    } else if has("no such file or directory") {
        "missing-path"
    } else if has("unknown option") || has("usage:") {
        "bad-arguments"
    } else if text.is_empty() {
        "no-message"
    } else {
        "unclassified"
    }
}

/// Verify what `git worktree add` built before any tool may run: the admin
/// record names this checkout and the run's store, the start commit and the
/// per-attempt branch are as pinned, and the index is clean. Returns the
/// checkout's identity and its `.git` pointer content.
async fn verify_checkout(
    dir: &Path,
    store: &Path,
    admin: &Path,
    checkout: &Path,
    branch: &str,
    base_oid: &str,
) -> Result<((u64, u64), Vec<u8>), IsolationError> {
    let fail = |reason: &str| IsolationError::FailClosed {
        reason: format!("worktree verification failed: {reason}"),
    };
    let checkout = std::fs::canonicalize(checkout)
        .map_err(|_| fail("the checkout directory does not exist"))?;
    let store = std::fs::canonicalize(store).map_err(|_| fail("the store does not exist"))?;
    let gitdir = std::fs::read_to_string(admin.join("gitdir"))
        .map_err(|_| fail("the administrative record has no gitdir"))?;
    if Path::new(gitdir.trim()) != checkout.join(".git") {
        return Err(fail("the administrative record names another checkout"));
    }
    let commondir = std::fs::read_to_string(admin.join("commondir"))
        .map_err(|_| fail("the administrative record has no commondir"))?;
    let common = std::fs::canonicalize(admin.join(commondir.trim()))
        .map_err(|_| fail("the common directory cannot be resolved"))?;
    if common != store {
        return Err(fail("the common directory is not the run's store"));
    }
    let head = git_run(
        "rev-parse head",
        admin_git(dir)
            .arg("--git-dir")
            .arg(admin)
            .args(["rev-parse", "--verify", "HEAD^{commit}"]),
    )
    .await?;
    if String::from_utf8_lossy(&head).trim() != base_oid {
        return Err(fail("the checkout is not at the pinned commit"));
    }
    let symbolic = git_run(
        "symbolic-ref",
        admin_git(dir)
            .arg("--git-dir")
            .arg(admin)
            .args(["symbolic-ref", "-q", "HEAD"]),
    )
    .await?;
    if String::from_utf8_lossy(&symbolic).trim() != format!("refs/heads/{branch}") {
        return Err(fail("the checkout is not on its per-attempt branch"));
    }
    let status = git_run(
        "status",
        admin_git(&checkout)
            .arg("--git-dir")
            .arg(admin)
            .arg("--work-tree")
            .arg(&checkout)
            .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"]),
    )
    .await?;
    if !status.is_empty() {
        return Err(fail("the fresh checkout is not clean"));
    }
    let identity =
        file_identity(&checkout).map_err(|_| fail("the checkout identity cannot be read"))?;
    let pointer = read_pointer(&checkout).map_err(|_| fail("the .git pointer cannot be read"))?;
    Ok((identity, pointer))
}

/// The `.git` pointer of a checkout, only if it is a small regular file.
fn read_pointer(checkout: &Path) -> std::io::Result<Vec<u8>> {
    let path = checkout.join(".git");
    let meta = std::fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.len() > 4096 {
        return Err(std::io::Error::other("not a small regular file"));
    }
    std::fs::read(path)
}

/// Remove one checkout this runtime provisioned: directory (identity already
/// verified by the caller), registration, and the branch only if it still
/// points at the start commit.
async fn remove_checkout(
    dir: &Path,
    store: &Path,
    admin: &Path,
    checkout: &Path,
    branch: &str,
    base_oid: &str,
) -> Result<(), IsolationError> {
    let path = checkout.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path))
        .await
        .map_err(|_| IsolationError::TeardownRefused {
            reason: "checkout removal task failed".to_string(),
        })?
        .map_err(|_| IsolationError::TeardownRefused {
            reason: "the checkout could not be removed".to_string(),
        })?;
    // Unregister exactly THIS attempt's administrative record. `git worktree
    // prune` would also drop every sibling whose checkout is momentarily
    // unrecognisable (a retained checkout with a damaged pointer), erasing the
    // registration of a change that still has to be recovered.
    remove_admin_record(store, admin).await?;
    git_run(
        "update-ref delete",
        store_git(dir, store)
            .args(["update-ref", "-d"])
            .arg(format!("refs/heads/{branch}"))
            .arg(base_oid),
    )
    .await
    .map_err(|_| IsolationError::TeardownRefused {
        reason: "the attempt branch was not removed (moved or missing)".to_string(),
    })?;
    Ok(())
}

/// Remove `admin` (`<store>/worktrees/<attempt>`), refusing anything else.
async fn remove_admin_record(store: &Path, admin: &Path) -> Result<(), IsolationError> {
    let expected_parent = store.join("worktrees");
    if admin.parent() != Some(expected_parent.as_path()) {
        return Err(IsolationError::TeardownRefused {
            reason: "the administrative record is not under the run's store".to_string(),
        });
    }
    let path = admin.to_path_buf();
    match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(IsolationError::TeardownRefused {
            reason: "the worktree registration could not be removed".to_string(),
        }),
    }
}

/// Best-effort rollback of a checkout whose creation or verification failed:
/// each step runs even if an earlier one failed, and only what this attempt
/// named (its own directory, registration and branch) is touched.
async fn undo_checkout(dir: &Path, store: &Path, checkout: &Path, branch: &str) {
    let path = checkout.to_path_buf();
    if let Ok(Err(error)) =
        tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("rollback could not remove an unverified checkout");
    }
    if let Some(name) = checkout.file_name() {
        let _ = remove_admin_record(store, &store.join("worktrees").join(name)).await;
    }
    let _ = git_run(
        "update-ref delete",
        store_git(dir, store)
            .args(["update-ref", "-d"])
            .arg(format!("refs/heads/{branch}")),
    )
    .await;
}

async fn remove_tree(dir: &Path) -> Result<(), IsolationError> {
    let path = dir.to_path_buf();
    match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(IsolationError::TeardownRefused {
            reason: "the run directory could not be removed; it is retained for recovery"
                .to_string(),
        }),
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Build `<root>/pending-<id>`, take its exclusive lock, write the intent
/// (naming the run and the directory's own identity), then publish it by an
/// atomic rename to `<root>/run-<id>`. Nothing prefixed `run-` exists before it
/// is complete and owned.
fn create_run_dir(
    root: &Path,
    id: &str,
    source: &str,
    base_oid: &str,
    created_at_ms: u64,
) -> Result<(PathBuf, OwnerLock), IsolationError> {
    use std::io::Write as _;

    let fail = |what: &str| IsolationError::FailClosed {
        reason: format!("cannot {what}"),
    };
    create_private_dir(root).map_err(|_| fail("create the worktree root"))?;
    let root = std::fs::canonicalize(root).map_err(|_| fail("resolve the worktree root"))?;
    let pending = root.join(format!("{PENDING_PREFIX}{id}"));
    std::fs::create_dir(&pending).map_err(|_| fail("create the run directory"))?;
    let mut lock = OwnerLock::new(
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(pending.join(LOCK_FILE))
            .map_err(|_| fail("create the owner lock"))?,
    );
    if !try_lock_exclusive(&lock).map_err(|_| fail("lock the run"))? {
        return Err(fail("lock a fresh run directory"));
    }
    lock.write_all(format!("{}\n", std::process::id()).as_bytes())
        .map_err(|_| fail("record the owner"))?;
    let (dev, ino) = file_identity(&pending).map_err(|_| fail("identify the run directory"))?;
    let intent = serde_json::json!({
        "schema": 1,
        "run": id,
        "dev": dev,
        "ino": ino,
        "pid": std::process::id(),
        "source": source,
        "base_oid": base_oid,
        "created_at_ms": created_at_ms,
    })
    .to_string();
    std::fs::write(pending.join(INTENT_FILE), intent).map_err(|_| fail("record intent"))?;
    let dir = root.join(format!("{RUN_PREFIX}{id}"));
    std::fs::rename(&pending, &dir).map_err(|_| fail("publish the run directory"))?;
    Ok((dir, lock))
}

#[cfg(unix)]
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;

    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(std::io::Error::other("not a directory"));
    }
    Ok((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_path: &Path) -> std::io::Result<(u64, u64)> {
    Err(std::io::Error::other(
        "worktree isolation requires a unix host",
    ))
}

/// `Ok(true)` when the exclusive non-blocking lock was taken, `Ok(false)` when
/// another open file description holds it.
#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;

    // SAFETY: flock on a descriptor owned by `file` for the duration of the call.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(not(unix))]
fn try_lock_exclusive(_file: &std::fs::File) -> std::io::Result<bool> {
    Err(std::io::Error::other(
        "worktree isolation requires a unix host",
    ))
}

/// The owner lock of a run: the descriptor holding the `flock`. A `flock`
/// belongs to the open file description, which a forked child shares until it
/// execs; closing our descriptor alone would leave the lock held by such a
/// copy. Dropping therefore unlocks explicitly, releasing it for every copy.
struct OwnerLock {
    file: std::fs::File,
}

impl OwnerLock {
    fn new(file: std::fs::File) -> Self {
        Self { file }
    }
}

impl std::ops::Deref for OwnerLock {
    type Target = std::fs::File;

    fn deref(&self) -> &std::fs::File {
        &self.file
    }
}

impl std::ops::DerefMut for OwnerLock {
    fn deref_mut(&mut self) -> &mut std::fs::File {
        &mut self.file
    }
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// True when `dir`'s intent names exactly this run (the directory name's
/// suffix) and this directory's own `(dev, ino)`: a copied marker in another
/// directory never matches.
fn intent_identifies(dir: &Path, suffix: &str) -> bool {
    let Some(identity) = file_identity(dir).ok() else {
        return false;
    };
    let Some(value) = std::fs::read_to_string(dir.join(INTENT_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        return false;
    };
    value.get("schema") == Some(&serde_json::json!(1))
        && value.get("run").and_then(|run| run.as_str()) == Some(suffix)
        && value.get("dev").and_then(|dev| dev.as_u64()) == Some(identity.0)
        && value.get("ino").and_then(|ino| ino.as_u64()) == Some(identity.1)
}

/// One recovery pass over the managed root.
fn reap_dead_runs(root: &Path) -> ReapReport {
    let mut report = ReapReport::default();
    let Ok(entries) = std::fs::read_dir(root) else {
        return report;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let suffix = name
            .strip_prefix(RUN_PREFIX)
            .or_else(|| name.strip_prefix(PENDING_PREFIX))
            .map(str::to_string);
        let real_dir = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        let (Some(suffix), true) = (suffix, real_dir) else {
            report.ambiguous.push(path);
            continue;
        };
        // An entry without a lock file is never inferred to be ours, empty or
        // not: it may be another allocator's work in progress. Our own probe
        // lock is released explicitly too: a child spawned meanwhile would
        // otherwise hold it and make the next pass read a live owner.
        let Ok(lock) = std::fs::OpenOptions::new()
            .read(true)
            .open(path.join(LOCK_FILE))
            .map(OwnerLock::new)
        else {
            report.ambiguous.push(path);
            continue;
        };
        // Identification comes first and never depends on lock state: only an
        // entry whose intent names exactly this run and directory is ever a
        // "live run" or removable; anything else is ambiguous on every pass.
        let identified = intent_identifies(&path, &suffix);
        // A dead owner never unlocked explicitly, so a child it was spawning may
        // still hold the descriptor until it execs, which clears in
        // microseconds; a live run holds it for good, so a short bounded retry
        // never frees one.
        let mut locked = try_lock_exclusive(&lock);
        for _ in 0..5 {
            if !matches!(locked, Ok(false)) || !identified {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            locked = try_lock_exclusive(&lock);
        }
        match locked {
            Ok(false) if identified => report.preserved_live += 1,
            Ok(true) if identified => {
                // Only a state directory that is verifiably absent or empty
                // means "nothing unreleased"; unreadable, replaced or non-directory
                // state is unknown and therefore quarantined, never deleted.
                let state_dir = path.join(STATE_DIR);
                let unreleased = match std::fs::symlink_metadata(&state_dir) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                    Ok(meta) if meta.is_dir() => std::fs::read_dir(&state_dir)
                        .map(|mut entries| entries.next().is_some())
                        .unwrap_or(true),
                    _ => true,
                };
                if unreleased {
                    report.quarantined.push(path);
                } else if std::fs::remove_dir_all(&path).is_ok() {
                    report.removed.push(path);
                } else {
                    tracing::warn!("a dead worktree run was not fully removed");
                    report.ambiguous.push(path);
                }
            }
            Ok(true | false) | Err(_) => report.ambiguous.push(path),
        }
    }
    report
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A committed repository with `a.txt` and `gone.txt`.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        git(dir.path(), &["init", "--quiet"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join("gone.txt"), "bye\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "base"]);
        dir
    }

    fn repo_with_file(name: &str) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        git(dir.path(), &["init", "--quiet"]);
        std::fs::write(dir.path().join(name), "m\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "module"]);
        dir
    }

    fn provider() -> (GitWorktreeIsolationProvider, tempfile::TempDir) {
        let root = tempfile::TempDir::new().unwrap();
        let provider = GitWorktreeIsolationProvider::new(root.path().join("worktrees"));
        (provider, root)
    }

    /// A dead run: lock free, intent naming it and its directory identity.
    fn dead_run(managed: &Path, id: &str) -> PathBuf {
        let dir = managed.join(format!("run-{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LOCK_FILE), "1\n").unwrap();
        let (dev, ino) = file_identity(&dir).unwrap();
        std::fs::write(
            dir.join(INTENT_FILE),
            serde_json::json!({"schema": 1, "run": id, "dev": dev, "ino": ino}).to_string(),
        )
        .unwrap();
        dir
    }

    fn source_state(repo: &Path) -> (String, String, String) {
        (
            git(repo, &["rev-parse", "HEAD"]),
            git(repo, &["branch", "--list"]),
            git(repo, &["status", "--porcelain"]),
        )
    }

    #[tokio::test]
    async fn two_children_get_distinct_linked_worktrees_sharing_one_store() {
        let repo = repo();
        let before = source_state(repo.path());
        let (provider, _root) = provider();
        let (a, b) = RUN_SCOPE
            .scope("wave".to_string(), async {
                let a = provider.start(repo.path()).await.unwrap();
                let b = provider.start(repo.path()).await.unwrap();
                (a, b)
            })
            .await;
        assert_eq!(a.backend(), ProvisioningTier::GitWorktree);
        assert_ne!(a.path(), b.path());
        let store = {
            let state = provider.state.lock().await;
            assert_eq!(state.runs.len(), 1, "one store per run");
            state.runs.values().next().unwrap().store.clone()
        };
        let list = git(&store, &["worktree", "list", "--porcelain"]);
        assert!(list.contains(a.path().to_str().unwrap()));
        assert!(list.contains(b.path().to_str().unwrap()));
        let branches = git(&store, &["branch", "--list"]);
        assert_eq!(branches.lines().count(), 2, "one branch per attempt");
        // A write by one child changes neither the source nor the sibling.
        std::fs::write(a.path().join("a.txt"), "changed\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(b.path().join("a.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(source_state(repo.path()), before);
        provider.stop(a).await.unwrap();
        provider.stop(b).await.unwrap();
        assert!(
            store.exists(),
            "a scoped run is held until its scope is closed"
        );
        // Another scope starting does not evict it.
        let other = RUN_SCOPE
            .scope("other".to_string(), async {
                provider.start(repo.path()).await.unwrap()
            })
            .await;
        assert!(store.exists(), "only an explicit close ends the scope");
        provider.close_scope("wave").await;
        assert!(!store.exists(), "closing the scope removes the idle run");
        provider.stop(other).await.unwrap();
        assert_eq!(source_state(repo.path()), before);
    }

    #[tokio::test]
    async fn diff_captures_add_change_delete_and_stop_removes_the_branch() {
        let repo = repo();
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        std::fs::write(handle.path().join("a.txt"), "two\n").unwrap();
        std::fs::write(handle.path().join("new.txt"), "new\n").unwrap();
        std::fs::remove_file(handle.path().join("gone.txt")).unwrap();
        let diff = provider.diff(&handle).await.unwrap();
        assert!(diff.diff.contains("+two"));
        assert!(diff.diff.contains("new file mode"));
        assert!(diff.diff.contains("deleted file mode"));
        assert_eq!(diff.backend, ProvisioningTier::GitWorktree);
        let checkout = handle.path().to_path_buf();
        provider.stop(handle).await.unwrap();
        assert!(!checkout.exists());
    }

    #[tokio::test]
    async fn dirty_unborn_and_non_git_baselines_are_refused_before_any_resource() {
        let (provider, root) = provider();
        let dirty = repo();
        std::fs::write(dirty.path().join("a.txt"), "dirty\n").unwrap();
        let error = provider.start(dirty.path()).await.unwrap_err();
        assert!(error.to_string().contains("uncommitted"), "{error}");
        let untracked = repo();
        std::fs::write(untracked.path().join("u.txt"), "u\n").unwrap();
        assert!(provider.start(untracked.path()).await.is_err());
        let unborn = tempfile::TempDir::new().unwrap();
        git(unborn.path(), &["init", "--quiet"]);
        let error = provider.start(unborn.path()).await.unwrap_err();
        assert!(error.to_string().contains("unborn"), "{error}");
        let plain = tempfile::TempDir::new().unwrap();
        assert!(provider.start(plain.path()).await.is_err());
        let runs = std::fs::read_dir(root.path().join("worktrees"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(runs, 0, "a refused baseline allocated nothing");
    }

    #[tokio::test]
    async fn a_grandchild_starts_from_its_immediate_parents_baseline_in_the_same_store() {
        let repo = repo();
        let (provider, _root) = provider();
        let parent = provider.start(repo.path()).await.unwrap();
        let child = provider.start(parent.path()).await.unwrap();
        let (parent_oid, child_oid) = {
            let state = provider.state.lock().await;
            assert_eq!(state.runs.len(), 1);
            (
                state.checkouts[parent.canonical_root()].base_oid.clone(),
                state.checkouts[child.canonical_root()].base_oid.clone(),
            )
        };
        assert_eq!(parent_oid, child_oid);
        assert_eq!(
            std::fs::read_to_string(child.path().join("a.txt")).unwrap(),
            "one\n"
        );
        provider.stop(child).await.unwrap();
        provider.stop(parent).await.unwrap();
    }

    #[tokio::test]
    async fn a_replaced_checkout_is_preserved_not_removed() {
        let repo = repo();
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        let path = handle.path().to_path_buf();
        let moved = path.with_extension("moved");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep.txt"), "keep\n").unwrap();
        let error = provider.stop(handle).await.unwrap_err();
        assert!(
            matches!(error, IsolationError::TeardownRefused { .. }),
            "{error}"
        );
        assert!(path.join("keep.txt").exists());
        assert!(moved.exists());
    }

    #[tokio::test]
    async fn unscoped_starts_pin_separate_stores() {
        let repo = repo();
        let (provider, _root) = provider();
        let a = provider.start(repo.path()).await.unwrap();
        let b = provider.start(repo.path()).await.unwrap();
        assert_eq!(provider.state.lock().await.runs.len(), 2);
        provider.stop(a).await.unwrap();
        provider.stop(b).await.unwrap();
    }

    #[tokio::test]
    async fn a_rewritten_git_pointer_fails_capture_and_keeps_the_source_untouched() {
        let repo = repo();
        let before = source_state(repo.path());
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        std::fs::write(
            handle.path().join(".git"),
            format!("gitdir: {}\n", repo.path().join(".git").display()),
        )
        .unwrap();
        std::fs::write(handle.path().join("a.txt"), "two\n").unwrap();
        let error = provider.diff(&handle).await.unwrap_err();
        assert!(error.to_string().contains(".git pointer"), "{error}");
        assert_eq!(
            source_state(repo.path()),
            before,
            "source index and refs untouched"
        );
        provider.stop(handle).await.unwrap();
    }

    #[tokio::test]
    async fn binary_changes_fail_capture_but_a_text_line_resembling_a_gitlink_is_valid() {
        let repo = repo();
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        std::fs::write(handle.path().join("blob.bin"), [0u8, 159, 146, 150, 0]).unwrap();
        let error = provider.diff(&handle).await.unwrap_err();
        assert!(error.to_string().contains("binary"), "{error}");
        std::fs::remove_file(handle.path().join("blob.bin")).unwrap();
        std::fs::write(handle.path().join("note.txt"), "Subproject commit abc\n").unwrap();
        let diff = provider.diff(&handle).await.unwrap();
        assert!(diff.diff.contains("+Subproject commit abc"));
        provider.stop(handle).await.unwrap();
    }

    #[test]
    fn git_stderr_is_classified_into_fixed_labels_only() {
        assert_eq!(
            classify_git_stderr(b"fatal: detected dubious ownership in repository at '/x'"),
            "unsafe-ownership"
        );
        assert_eq!(
            classify_git_stderr(b"fatal: not a git repository (or any parent)"),
            "not-a-repository"
        );
        assert_eq!(
            classify_git_stderr(b"error: open(\"a\"): Permission denied"),
            "permission-denied"
        );
        assert_eq!(classify_git_stderr(b"secret filename"), "unclassified");
        assert_eq!(classify_git_stderr(b""), "no-message");
    }

    #[test]
    fn raw_diff_metadata_decides_gitlinks_and_admin_paths() {
        let gitlink = b":000000 160000 0000 1111 A\0vendor/dep\0";
        assert_eq!(unsupported_raw_entry(gitlink), Some("a gitlink entry"));
        let admin = b":000000 100644 0000 1111 A\0sub/.GIT/config\0";
        assert_eq!(unsupported_raw_entry(admin), Some("an administrative path"));
        let plain = b":100644 100644 0000 1111 M\0src/a.rs\0";
        assert_eq!(unsupported_raw_entry(plain), None);
    }

    #[tokio::test]
    async fn ignored_child_output_fails_capture_even_beside_a_tracked_edit() {
        let repo = tempfile::TempDir::new().unwrap();
        git(repo.path(), &["init", "--quiet"]);
        std::fs::write(repo.path().join(".gitignore"), "out/\n").unwrap();
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "--quiet", "-m", "base"]);
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        std::fs::create_dir(handle.path().join("out")).unwrap();
        std::fs::write(handle.path().join("out/x"), "built\n").unwrap();
        let error = provider.diff(&handle).await.unwrap_err();
        assert!(error.to_string().contains("ignored output"), "{error}");
        std::fs::write(handle.path().join("a.txt"), "edited\n").unwrap();
        let error = provider.diff(&handle).await.unwrap_err();
        assert!(error.to_string().contains("ignored output"), "{error}");
        provider.stop(handle).await.unwrap();
    }

    #[tokio::test]
    async fn assume_unchanged_index_flags_refuse_the_baseline() {
        let repo = repo();
        git(
            repo.path(),
            &["update-index", "--assume-unchanged", "a.txt"],
        );
        std::fs::write(repo.path().join("a.txt"), "hidden edit\n").unwrap();
        let (provider, _root) = provider();
        let error = provider.start(repo.path()).await.unwrap_err();
        assert!(error.to_string().contains("assume-unchanged"), "{error}");
    }

    #[tokio::test]
    async fn git_failures_carry_no_output_and_git_sees_a_minimal_environment() {
        let dir = tempfile::TempDir::new().unwrap();
        let error = git_run(
            "probe",
            admin_git(dir.path()).args(["rev-parse", "--verify", "secret-branch-name"]),
        )
        .await
        .unwrap_err();
        let text = error.to_string();
        assert!(!text.contains("secret-branch-name"), "{text}");
        assert!(text.contains("exit status"), "{text}");
        let env = git_run(
            "env",
            admin_git(dir.path()).args(["-c", "alias.e=!env", "e"]),
        )
        .await
        .unwrap();
        let env = String::from_utf8_lossy(&env);
        assert!(env.contains("HOME=/nonexistent"), "{env}");
        assert!(
            !env.contains("USER=") && !env.contains("SHELL=") && !env.contains("TMPDIR="),
            "ambient variables leaked into git: {env}"
        );
    }

    #[tokio::test]
    async fn without_an_enforcing_sandbox_the_source_is_never_inspected() {
        let repo = repo();
        let root = tempfile::TempDir::new().unwrap();
        let provider = GitWorktreeIsolationProvider::with_sandbox(
            root.path().join("worktrees"),
            Arc::new(crate::adapters::sandbox::NoOpSandbox),
        );
        let error = provider.start(repo.path()).await.unwrap_err();
        assert!(error.to_string().contains("enforcing sandbox"), "{error}");
        assert!(!root.path().join("worktrees").exists(), "nothing allocated");
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[tokio::test]
    async fn inspection_and_seeding_run_under_landlock_and_cannot_write_outside() {
        use crate::adapters::sandbox::landlock::{LandlockSandbox, MIN_ABI, require_landlock};

        if !require_landlock("worktree_inspection_under_landlock", MIN_ABI) {
            return;
        }
        let abi = LandlockSandbox::probe().unwrap();
        let scratch = tempfile::TempDir::new().unwrap();
        let sandbox = LandlockSandbox::new(
            abi,
            Vec::new(),
            &[std::fs::canonicalize(scratch.path()).unwrap()],
        )
        .unwrap();
        let repo = repo();
        let before = source_state(repo.path());
        let root = tempfile::TempDir::new().unwrap();
        let provider = GitWorktreeIsolationProvider::with_sandbox(
            root.path().join("worktrees"),
            Arc::new(sandbox),
        );
        let handle = match provider.start(repo.path()).await {
            Ok(handle) => handle,
            Err(error) => {
                // TEST-ONLY diagnosis (temporary repository, nothing sensitive):
                // production keeps git's stderr withheld.
                let confiner = &provider;
                let capture = move |mut cmd: Command| async move {
                    if let Err(error) = confiner.confine(&mut cmd, None).await {
                        return format!("confine failed: {error}");
                    }
                    match cmd.output().await {
                        Ok(out) => format!(
                            "status={:?} stdout={:?} stderr={:?}",
                            out.status.code(),
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        ),
                        Err(error) => format!("spawn error: {error}"),
                    }
                };
                let mut plain = admin_git(repo.path());
                plain
                    .arg("-C")
                    .arg(repo.path())
                    .args(["rev-parse", "--show-toplevel"]);
                let mut traced = admin_git(repo.path());
                traced
                    .env("GIT_TRACE", "1")
                    .arg("-C")
                    .arg(repo.path())
                    .args(["rev-parse", "--show-toplevel"]);
                let mut shell = Command::new("/bin/sh");
                shell.arg("-c").arg(format!(
                    "id; ls -ld {0} {0}/.git; ls -ld / /tmp; cat /proc/self/mountinfo | head -5",
                    repo.path().display()
                ));
                let (plain, traced, shell) = (
                    capture(plain).await,
                    capture(traced).await,
                    capture(shell).await,
                );
                panic!(
                    "start failed: {error}\nconfined git: {plain}\ntrace: {traced}\nshell: {shell}"
                );
            }
        };
        // Witness: a command confined for inspection cannot write anywhere;
        // one confined for seeding writes only its run directory.
        let outside = scratch.path().join("outside");
        let mut probe = Command::new("/bin/sh");
        probe
            .arg("-c")
            .arg(format!("echo x > {}", outside.display()));
        provider.confine(&mut probe, None).await.unwrap();
        assert!(!probe.status().await.unwrap().success());
        assert!(!outside.exists(), "read-only inspection wrote a file");
        let run_dir = std::fs::canonicalize(root.path().join("worktrees")).unwrap();
        let mut probe = Command::new("/bin/sh");
        probe.arg("-c").arg(format!(
            "echo x > {}/inside; echo x > {}",
            run_dir.display(),
            outside.display()
        ));
        provider.confine(&mut probe, Some(&run_dir)).await.unwrap();
        assert!(!probe.status().await.unwrap().success());
        assert!(run_dir.join("inside").exists(), "positive control");
        assert!(!outside.exists(), "seeding wrote outside its run directory");
        provider.stop(handle).await.unwrap();
        assert_eq!(source_state(repo.path()), before);
    }

    #[tokio::test]
    async fn recovery_binds_ownership_to_the_exact_run_and_directory() {
        let repo = repo();
        let (provider, root) = provider();
        let live = provider.start(repo.path()).await.unwrap();
        let managed = root.path().join("worktrees");
        let dead = dead_run(&managed, "deadbeef");
        // A copied marker: another directory carrying the dead run's intent.
        let copied = managed.join("run-copied");
        std::fs::create_dir_all(&copied).unwrap();
        std::fs::write(copied.join(LOCK_FILE), "").unwrap();
        std::fs::copy(dead.join(INTENT_FILE), copied.join(INTENT_FILE)).unwrap();
        // An empty prefixed directory (another allocator's window) and a
        // prefixed directory with a lock but no intent.
        let empty = managed.join("run-empty");
        std::fs::create_dir_all(&empty).unwrap();
        let no_intent = managed.join("run-nointent");
        std::fs::create_dir_all(&no_intent).unwrap();
        std::fs::write(no_intent.join(LOCK_FILE), "").unwrap();
        let other = managed.join("not-a-run");
        std::fs::create_dir_all(&other).unwrap();
        let other_provider = GitWorktreeIsolationProvider::new(managed.clone());
        let first = other_provider.recover().await.unwrap();
        assert_eq!(first.removed, vec![dead.clone()]);
        assert_eq!(first.preserved_live, 1, "the live run's lock is honoured");
        assert_eq!(first.ambiguous.len(), 4);
        assert!(copied.exists() && empty.exists() && no_intent.exists() && other.exists());
        assert!(live.path().exists() && !dead.exists());
        let second = other_provider.recover().await.unwrap();
        assert!(second.removed.is_empty());
        provider.stop(live).await.unwrap();
    }

    #[tokio::test]
    async fn a_dead_run_holding_an_unreleased_checkout_is_quarantined_not_deleted() {
        let (provider, root) = provider();
        let managed = root.path().join("worktrees");
        let dead = dead_run(&managed, "feedface");
        std::fs::create_dir_all(dead.join(STATE_DIR)).unwrap();
        std::fs::write(dead.join(STATE_DIR).join("attempt"), "unreleased\n").unwrap();
        let report = provider.recover().await.unwrap();
        assert_eq!(report.quarantined, vec![dead.clone()]);
        assert!(report.removed.is_empty() && dead.exists());
        std::fs::remove_file(dead.join(STATE_DIR).join("attempt")).unwrap();
        let report = provider.recover().await.unwrap();
        assert_eq!(report.removed, vec![dead]);
    }

    #[tokio::test]
    async fn a_live_attempt_is_recorded_unreleased_until_stop() {
        let repo = repo();
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        let state_dir = {
            let state = provider.state.lock().await;
            state.runs.values().next().unwrap().dir.join(STATE_DIR)
        };
        assert_eq!(std::fs::read_dir(&state_dir).unwrap().count(), 1);
        provider.stop(handle).await.unwrap();
        assert!(!state_dir.exists() || std::fs::read_dir(&state_dir).unwrap().count() == 0);
    }

    #[tokio::test]
    async fn a_baseline_with_a_gitlink_is_refused_before_any_resource() {
        let repo = repo();
        let module = repo_with_file("m.txt");
        git(
            repo.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                module.path().to_str().unwrap(),
                "sub",
            ],
        );
        git(repo.path(), &["commit", "--quiet", "-m", "add submodule"]);
        assert!(
            git(repo.path(), &["status", "--porcelain"])
                .trim()
                .is_empty(),
            "the fixture is a clean, committed baseline"
        );
        let (provider, root) = provider();
        let error = provider.start(repo.path()).await.unwrap_err();
        assert!(error.to_string().contains("gitlinks"), "{error}");
        assert!(!root.path().join("worktrees").exists());
    }

    #[tokio::test]
    async fn a_nested_git_entry_fails_capture_before_git_can_drop_it() {
        let repo = repo();
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        std::fs::create_dir_all(handle.path().join("deep/.git")).unwrap();
        std::fs::write(handle.path().join("deep/.git/config"), "x").unwrap();
        std::fs::write(handle.path().join("a.txt"), "edited\n").unwrap();
        let error = provider.diff(&handle).await.unwrap_err();
        assert!(error.to_string().contains("administrative path"), "{error}");
        assert!(handle.path().join("deep/.git/config").exists());
        provider.stop(handle).await.unwrap();
    }

    #[tokio::test]
    async fn the_patch_names_its_target_branch_and_an_empty_patch_stays_empty() {
        let repo = repo();
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        let empty = provider.diff(&handle).await.unwrap();
        assert!(empty.is_empty());
        std::fs::write(handle.path().join("a.txt"), "two\n").unwrap();
        let diff = provider.diff(&handle).await.unwrap();
        let head = git(repo.path(), &["symbolic-ref", "HEAD"]);
        assert!(
            diff.diff
                .starts_with(&format!("{TARGET_REF_HEADER}{}\n", head.trim())),
            "{}",
            diff.diff
        );
        provider.stop(handle).await.unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_state_entry_quarantines_instead_of_releasing() {
        let (provider, root) = provider();
        let managed = root.path().join("worktrees");
        let dead = dead_run(&managed, "cafebabe");
        std::fs::write(dead.join(STATE_DIR), "not a directory").unwrap();
        let report = provider.recover().await.unwrap();
        assert_eq!(report.quarantined, vec![dead.clone()]);
        assert!(dead.exists());
    }

    #[tokio::test]
    async fn a_retargeted_managed_root_refuses_new_runs_and_recovers_nothing() {
        let repo = repo();
        let (provider, root) = provider();
        let managed = root.path().join("worktrees");
        let first = provider.start(repo.path()).await.unwrap();
        provider.stop(first).await.unwrap();
        let moved = root.path().join("moved");
        std::fs::rename(&managed, &moved).unwrap();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &managed).unwrap();
        let error = provider.start(repo.path()).await.unwrap_err();
        assert!(error.to_string().contains("changed identity"), "{error}");
        let report = provider.recover().await.unwrap();
        assert!(report.removed.is_empty() && !report.ambiguous.is_empty());
    }

    #[tokio::test]
    async fn stopping_a_sibling_keeps_a_retained_checkouts_registration() {
        let repo = repo();
        let (provider, _root) = provider();
        let (kept, other) = RUN_SCOPE
            .scope("wave".to_string(), async {
                (
                    provider.start(repo.path()).await.unwrap(),
                    provider.start(repo.path()).await.unwrap(),
                )
            })
            .await;
        // A damaged pointer makes the kept checkout look stale to `git worktree prune`.
        std::fs::remove_file(kept.path().join(".git")).unwrap();
        let store = {
            let state = provider.state.lock().await;
            state.runs.values().next().unwrap().store.clone()
        };
        provider.stop(other).await.unwrap();
        let list = git(&store, &["worktree", "list", "--porcelain"]);
        assert!(list.contains(kept.path().to_str().unwrap()), "{list}");
        std::mem::forget(kept);
    }

    #[tokio::test]
    async fn a_copied_marker_entry_is_reported_identically_on_every_pass_and_never_removed() {
        let (provider, root) = provider();
        let managed = root.path().join("worktrees");
        let genuine = dead_run(&managed, "00112233");
        let copied = managed.join("run-0123456789abcdef");
        std::fs::create_dir_all(&copied).unwrap();
        std::fs::copy(genuine.join(INTENT_FILE), copied.join(INTENT_FILE)).unwrap();
        std::fs::write(copied.join(LOCK_FILE), "1\n").unwrap();
        // Hold the decoy's lock from outside: a held lock must not turn an
        // unidentified entry into a "live run" or hide it from the report.
        let holder = std::fs::File::open(copied.join(LOCK_FILE)).unwrap();
        assert!(try_lock_exclusive(&holder).unwrap());
        let first = provider.recover().await.unwrap();
        assert_eq!(first.preserved_live, 0);
        assert!(first.ambiguous.contains(&copied), "{first:?}");
        drop(holder);
        let second = provider.recover().await.unwrap();
        assert_eq!(
            first.ambiguous,
            second
                .ambiguous
                .clone()
                .into_iter()
                .filter(|p| *p == copied)
                .collect::<Vec<_>>()
        );
        assert!(copied.exists() && !genuine.exists());
        let third = provider.recover().await.unwrap();
        assert_eq!(second.ambiguous, third.ambiguous);
    }

    // ───────────── crash barriers of the lifecycle (Story 23.7 AC4) ─────────────

    /// A point of the allocate → work → capture → release → remove lifecycle at
    /// which the owning process may die.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Barrier {
        /// `pending-<id>` exists with its lock, intent not yet written.
        PendingNoIntent,
        /// Intent written, atomic publish (rename) not yet done.
        PendingWithIntent,
        /// `run-<id>` published, store not yet created.
        PublishedUnseeded,
        /// The bare store exists but was never fetched into.
        StoreHalfInit,
        /// Store seeded and pinned, no attempt recorded.
        StoreSeeded,
        /// The attempt is recorded unreleased, its checkout does not exist.
        MarkerRecorded,
        /// Checkout added and verified: the child is (was) running.
        CheckoutAdded,
        /// The child finished and its change was captured (`diff`), not released.
        Captured,
        /// Teardown began: the checkout directory is gone, registration and
        /// branch remain.
        CheckoutRemoved,
        /// Teardown: registration removed, branch remains.
        AdminRemoved,
        /// Teardown: checkout, registration and branch removed; the unreleased
        /// marker remains (died before releasing).
        BranchRemoved,
        /// Released (marker removed); the run directory itself remains.
        Released,
    }

    /// What recovery must do with the entry a crash at a barrier leaves.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Class {
        /// Positively identified, nothing unreleased: removed on the first pass.
        Removed,
        /// Identified but holds an unreleased attempt: kept, reported every pass.
        Quarantined,
        /// Not positively identified: untouched, reported every pass.
        Ambiguous,
    }

    const ALL_BARRIERS: [(Barrier, Class); 12] = [
        (Barrier::PendingNoIntent, Class::Ambiguous),
        (Barrier::PendingWithIntent, Class::Removed),
        (Barrier::PublishedUnseeded, Class::Removed),
        (Barrier::StoreHalfInit, Class::Removed),
        (Barrier::StoreSeeded, Class::Removed),
        (Barrier::MarkerRecorded, Class::Quarantined),
        (Barrier::CheckoutAdded, Class::Quarantined),
        (Barrier::Captured, Class::Quarantined),
        (Barrier::CheckoutRemoved, Class::Quarantined),
        (Barrier::AdminRemoved, Class::Quarantined),
        (Barrier::BranchRemoved, Class::Quarantined),
        (Barrier::Released, Class::Removed),
    ];

    /// Drive the REAL allocation, capture and teardown functions up to
    /// `barrier`, then let the owner die (every descriptor and lock closed, no
    /// cleanup run). Returns the managed root and the entry left in it.
    async fn crash_at(repo: &Path, root: &Path, barrier: Barrier) -> PathBuf {
        let managed = root.join("worktrees");
        let oid = git(repo, &["rev-parse", "HEAD"]).trim().to_string();
        let source = repo.to_string_lossy().into_owned();
        let provider = GitWorktreeIsolationProvider::new(managed.clone());
        let entry = match barrier {
            Barrier::PendingNoIntent | Barrier::PendingWithIntent | Barrier::PublishedUnseeded => {
                let (dir, lock) = create_run_dir(&managed, "crash0001", &source, &oid, 1).unwrap();
                drop(lock);
                if barrier == Barrier::PublishedUnseeded {
                    dir
                } else {
                    // The rename preserves the inode, so un-publishing the real
                    // output is exactly the state before the rename.
                    let pending = managed.join("pending-crash0001");
                    std::fs::rename(&dir, &pending).unwrap();
                    if barrier == Barrier::PendingNoIntent {
                        std::fs::remove_file(pending.join(INTENT_FILE)).unwrap();
                    }
                    pending
                }
            }
            Barrier::StoreHalfInit => {
                let (dir, lock) = create_run_dir(&managed, "crash0001", &source, &oid, 1).unwrap();
                drop(lock);
                git(&dir, &["init", "--bare", "--quiet", STORE_DIR]);
                dir
            }
            Barrier::StoreSeeded | Barrier::MarkerRecorded => {
                let dir = {
                    let mut state = provider.state.lock().await;
                    let id = provider
                        .create_run(&mut state, None, repo, &oid, None)
                        .await
                        .unwrap();
                    let dir = state.runs[&id].dir.clone();
                    if barrier == Barrier::MarkerRecorded {
                        // The real add_checkout, then its checkout/registration/
                        // branch undone: what remains is the recorded attempt.
                        let (canonical, record) =
                            provider.add_checkout(&state, &id, &oid).await.unwrap();
                        let store = state.runs[&id].store.clone();
                        undo_checkout(&dir, &store, &canonical, &record.branch).await;
                    }
                    dir
                };
                dir
            }
            _ => {
                let handle = provider.start(repo).await.unwrap();
                let (dir, store, record) = {
                    let state = provider.state.lock().await;
                    let record = state.checkouts.values().next().unwrap().clone();
                    let run = &state.runs[&record.run];
                    (run.dir.clone(), run.store.clone(), record)
                };
                let checkout = handle.path().to_path_buf();
                std::fs::write(checkout.join("child.txt"), "the child's work\n").unwrap();
                match barrier {
                    Barrier::Captured => {
                        let diff = provider.diff(&handle).await.unwrap();
                        assert!(!diff.is_empty(), "the change was captured before the crash");
                    }
                    Barrier::CheckoutRemoved => std::fs::remove_dir_all(&checkout).unwrap(),
                    Barrier::AdminRemoved => {
                        std::fs::remove_dir_all(&checkout).unwrap();
                        std::fs::remove_dir_all(&record.admin).unwrap();
                    }
                    Barrier::BranchRemoved | Barrier::Released => {
                        remove_checkout(
                            &dir,
                            &store,
                            &record.admin,
                            &checkout,
                            &record.branch,
                            &record.base_oid,
                        )
                        .await
                        .unwrap();
                        if barrier == Barrier::Released {
                            std::fs::remove_file(dir.join(STATE_DIR).join(&record.name)).unwrap();
                        }
                    }
                    _ => {}
                }
                // The process is gone: no stop(), no cleanup, only closed locks.
                std::mem::forget(handle);
                dir
            }
        };
        drop(provider);
        entry
    }

    /// AC4: for a crash at EVERY barrier, a fresh launcher classifies the entry
    /// exactly as the barrier requires (identified-and-empty removed; unreleased
    /// quarantined; unidentified ambiguous), a second pass neither deletes more
    /// nor reports differently, the user's repository is untouched, and new work
    /// still starts beside what was preserved.
    #[tokio::test]
    async fn ac4_a_crash_at_every_lifecycle_barrier_is_classified_and_never_over_deleted() {
        for (barrier, class) in ALL_BARRIERS {
            let repo = repo();
            let before = source_state(repo.path());
            let root = tempfile::TempDir::new().unwrap();
            let entry = crash_at(repo.path(), root.path(), barrier).await;
            assert!(entry.exists(), "{barrier:?}: the crash left an entry");

            let fresh = GitWorktreeIsolationProvider::new(root.path().join("worktrees"));
            let first = fresh.recover().await.unwrap();
            let second = fresh.recover().await.unwrap();
            match class {
                Class::Removed => {
                    assert_eq!(first.removed, vec![entry.clone()], "{barrier:?}: {first:?}");
                    assert!(first.quarantined.is_empty() && first.ambiguous.is_empty());
                    assert!(!entry.exists(), "{barrier:?}: removed");
                    assert!(
                        second.removed.is_empty()
                            && second.quarantined.is_empty()
                            && second.ambiguous.is_empty(),
                        "{barrier:?}: a second pass finds nothing more: {second:?}"
                    );
                }
                Class::Quarantined => {
                    assert_eq!(
                        first.quarantined,
                        vec![entry.clone()],
                        "{barrier:?}: {first:?}"
                    );
                    assert!(first.removed.is_empty() && first.ambiguous.is_empty());
                    assert_eq!(second.quarantined, first.quarantined, "{barrier:?}: stable");
                    assert!(
                        second.removed.is_empty(),
                        "{barrier:?}: nothing deleted later"
                    );
                    assert!(entry.exists(), "{barrier:?}: preserved");
                    assert_eq!(
                        std::fs::read_dir(entry.join(STATE_DIR)).unwrap().count(),
                        1,
                        "{barrier:?}: the unreleased marker is intact"
                    );
                    if matches!(barrier, Barrier::CheckoutAdded | Barrier::Captured) {
                        let kept = std::fs::read_dir(entry.join(CHECKOUTS_DIR))
                            .unwrap()
                            .next()
                            .expect("the checkout directory")
                            .unwrap()
                            .path();
                        assert_eq!(
                            std::fs::read_to_string(kept.join("child.txt")).unwrap(),
                            "the child's work\n",
                            "{barrier:?}: the child's files are still there"
                        );
                    }
                }
                Class::Ambiguous => {
                    assert_eq!(
                        first.ambiguous,
                        vec![entry.clone()],
                        "{barrier:?}: {first:?}"
                    );
                    assert!(first.removed.is_empty() && first.quarantined.is_empty());
                    assert_eq!(second.ambiguous, first.ambiguous, "{barrier:?}: stable");
                    assert!(entry.exists(), "{barrier:?}: untouched");
                }
            }
            assert_eq!(
                source_state(repo.path()),
                before,
                "{barrier:?}: source untouched"
            );

            // New work proceeds beside whatever was preserved, and never disturbs it.
            let handle = fresh.start(repo.path()).await.unwrap();
            fresh.stop(handle).await.unwrap();
            if class != Class::Removed {
                assert!(
                    entry.exists(),
                    "{barrier:?}: still preserved after new work"
                );
            }
        }
    }

    /// A forked child shares the owner lock's open file description until it
    /// execs. A dead owner's run must still be reaped while such a copy lives.
    #[test]
    fn a_dead_owner_is_reaped_while_a_copy_of_its_lock_descriptor_lives() {
        let source = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let (dir, lock) = create_run_dir(
            root.path(),
            "copy0001",
            &source.path().to_string_lossy(),
            "0",
            1,
        )
        .unwrap();
        let inherited = lock.try_clone().unwrap();
        drop(lock);
        let report = reap_dead_runs(&std::fs::canonicalize(root.path()).unwrap());
        assert_eq!(report.removed, vec![dir.clone()], "{report:?}");
        assert_eq!(report.preserved_live, 0);
        assert!(!dir.exists());
        drop(inherited);
    }

    /// A live owner (its lock not dropped) is preserved even with a copy.
    #[test]
    fn a_live_owner_is_preserved_even_when_its_descriptor_is_copied() {
        let source = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let (dir, lock) = create_run_dir(
            root.path(),
            "copy0002",
            &source.path().to_string_lossy(),
            "0",
            1,
        )
        .unwrap();
        let _inherited = lock.try_clone().unwrap();
        let report = reap_dead_runs(&std::fs::canonicalize(root.path()).unwrap());
        assert_eq!(report.preserved_live, 1, "{report:?}");
        assert!(report.removed.is_empty() && dir.exists());
        drop(lock);
    }

    /// AC4 (live class): a run whose owner is alive is never touched, at any
    /// point where it holds work.
    #[tokio::test]
    async fn ac4_a_live_owner_is_preserved_by_a_second_launcher() {
        let repo = repo();
        let (owner, root) = provider();
        let handle = owner.start(repo.path()).await.unwrap();
        std::fs::write(handle.path().join("child.txt"), "live\n").unwrap();
        let other = GitWorktreeIsolationProvider::new(root.path().join("worktrees"));
        let report = other.recover().await.unwrap();
        assert_eq!(report.preserved_live, 1, "{report:?}");
        assert!(report.removed.is_empty() && report.quarantined.is_empty());
        assert_eq!(
            std::fs::read_to_string(handle.path().join("child.txt")).unwrap(),
            "live\n"
        );
        owner.stop(handle).await.unwrap();
    }
}
