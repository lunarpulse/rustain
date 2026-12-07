//! Story 23.7 (AC1–4): one linked Git worktree per child.
//!
//! Unlike the scratch copy, a worktree checkout shares an object store with its
//! siblings but has its own branch, index and registered administrative record.
//! The store is **runtime-managed and outside every child write grant**: a run
//! owns `<managed_root>/run-<id>/` holding `repo.git` (a bare repository seeded
//! from the pinned commit of the user's repository, never a branch published
//! into it), the per-attempt checkouts under `checkouts/`, an exclusively
//! `flock`ed `owner.lock` and a private `intent.json` written before any other
//! resource exists.
//!
//! Trust model (R2 review surface):
//! * Only `checkouts/<attempt>` is ever granted to a child. The store, the
//!   per-checkout admin record (`repo.git/worktrees/<attempt>`), sibling
//!   checkouts and the lock/intent files sit outside that grant.
//! * The `.git` file inside a checkout is an **untrusted pointer**. Every trusted
//!   Git command names the admin directory and the work tree explicitly
//!   (`--git-dir`/`--work-tree`) from identities recorded at provisioning; it
//!   never rediscovers anything from the checkout.
//! * Trusted Git runs with a fixed executable, no hooks, no fsmonitor, no
//!   attributes/excludes file, no system/global configuration, no credentials in
//!   its environment and no external diff or text conversion. The store's
//!   configuration is trusted (the child cannot write it), so no filter or
//!   driver is defined for repository content to select.
//! * Cleanup removes only records this runtime created and still holds: the
//!   checkout directory is checked against the `(dev, ino)` recorded at
//!   provisioning, the registration is pruned and the branch is deleted only if
//!   it still points at the start commit. Crash recovery removes a whole run
//!   directory only when its `owner.lock` can be taken (no live owner) and its
//!   `intent.json` identifies it; anything else is preserved and reported.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::domain::clock::{Clock, SystemClock};
use crate::domain::models::{IsolationError, IsolationHandle, ProvisioningTier, UnifiedDiff};
use crate::domain::ports::IsolationProvider;

const RUN_PREFIX: &str = "run-";
const LOCK_FILE: &str = "owner.lock";
const INTENT_FILE: &str = "intent.json";
const STORE_DIR: &str = "repo.git";
const CHECKOUTS_DIR: &str = "checkouts";
const BASE_REF: &str = "refs/rustain/base";
const BRANCH_PREFIX: &str = "rustain/";
const NAME_ALPHABET: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

/// What a recovery pass did. Counts and paths only.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReapReport {
    /// Run directories removed: no live owner and positively identified.
    pub removed: Vec<PathBuf>,
    /// Run directories whose owner still holds the lock.
    pub preserved_live: usize,
    /// Entries that could not be positively identified; left untouched.
    pub ambiguous: Vec<PathBuf>,
}

#[derive(Clone)]
struct Checkout {
    run: String,
    name: String,
    admin: PathBuf,
    branch: String,
    base_oid: String,
    identity: (u64, u64),
}

struct Run {
    dir: PathBuf,
    store: PathBuf,
    live: usize,
    _lock: std::fs::File,
}

#[derive(Default)]
struct State {
    runs: HashMap<String, Run>,
    checkouts: HashMap<PathBuf, Checkout>,
}

/// The `Git worktree` isolation backend.
#[derive(Clone)]
pub struct GitWorktreeIsolationProvider {
    clock: Arc<dyn Clock>,
    managed_root: PathBuf,
    state: Arc<Mutex<State>>,
    recovered: Arc<AtomicBool>,
}

impl GitWorktreeIsolationProvider {
    pub fn new(managed_root: PathBuf) -> Self {
        Self::with_clock(managed_root, Arc::new(SystemClock::default()))
    }

    pub fn with_clock(managed_root: PathBuf, clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            managed_root,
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
        tokio::task::spawn_blocking(move || reap_dead_runs(&root))
            .await
            .map_err(|error| IsolationError::FailClosed {
                reason: format!("worktree recovery task failed: {error}"),
            })
    }

    async fn ensure_recovered(&self) {
        if self.recovered.swap(true, Ordering::AcqRel) {
            return;
        }
        match self.recover().await {
            Ok(report) => {
                if !report.ambiguous.is_empty() {
                    tracing::warn!(
                        count = report.ambiguous.len(),
                        "unidentified entries under the worktree root were preserved"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(%error, "worktree recovery pass failed");
                self.recovered.store(false, Ordering::Release);
            }
        }
    }

    fn now_ms(&self) -> Result<u64, IsolationError> {
        u64::try_from(self.clock.wall_now_ms()).map_err(|_| IsolationError::FailClosed {
            reason: "wall clock reported a pre-epoch time".to_string(),
        })
    }

    /// Verify the source is a clean, born repository root and return its HEAD.
    async fn verify_source(&self, source: &Path) -> Result<String, IsolationError> {
        let toplevel = git_stdout(admin_git(source).args(["rev-parse", "--show-toplevel"]))
            .await
            .map_err(|_| refuse("the workspace is not a Git repository"))?;
        let toplevel = PathBuf::from(String::from_utf8_lossy(&toplevel).trim());
        let toplevel = std::fs::canonicalize(&toplevel).unwrap_or(toplevel);
        if toplevel != source {
            return Err(refuse(
                "the workspace is not the root of its Git repository",
            ));
        }
        let head = git_stdout(admin_git(source).args(["rev-parse", "--verify", "HEAD^{commit}"]))
            .await
            .map_err(|_| refuse("the repository has no commit to branch from (unborn HEAD)"))?;
        let head = String::from_utf8_lossy(&head).trim().to_string();
        // `GIT_OPTIONAL_LOCKS=0`: reading the user's repository never refreshes
        // (writes) its index.
        let status = git_stdout(admin_git(source).env("GIT_OPTIONAL_LOCKS", "0").args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
        ]))
        .await?;
        if !status.is_empty() {
            return Err(refuse(
                "the workspace has uncommitted changes that a worktree checkout cannot carry; commit or stash them first",
            ));
        }
        Ok(head)
    }

    /// Allocate a run directory, record intent, then seed the store.
    async fn create_run(
        &self,
        state: &mut State,
        source: &Path,
        oid: &str,
    ) -> Result<String, IsolationError> {
        let run_id = opaque_name();
        let intent = serde_json::json!({
            "schema": 1,
            "pid": std::process::id(),
            "source": source.to_string_lossy(),
            "base_oid": oid,
            "created_at_ms": self.now_ms()?,
        })
        .to_string();
        let root = self.managed_root.clone();
        let dir_name = format!("{RUN_PREFIX}{run_id}");
        let (dir, lock) =
            tokio::task::spawn_blocking(move || create_run_dir(&root, &dir_name, &intent))
                .await
                .map_err(|error| IsolationError::FailClosed {
                    reason: format!("worktree run allocation task failed: {error}"),
                })??;
        let store = dir.join(STORE_DIR);
        let seeded = seed_store(&dir, &store, source, oid).await;
        if let Err(error) = seeded {
            remove_tree(&dir).await;
            return Err(error);
        }
        state.runs.insert(
            run_id.clone(),
            Run {
                dir,
                store,
                live: 0,
                _lock: lock,
            },
        );
        Ok(run_id)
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
        let name = opaque_name();
        let branch = format!("{BRANCH_PREFIX}{name}");
        let checkouts = dir.join(CHECKOUTS_DIR);
        let checkout = checkouts.join(&name);
        {
            let checkouts = checkouts.clone();
            tokio::task::spawn_blocking(move || create_private_dir(&checkouts))
                .await
                .map_err(|error| IsolationError::FailClosed {
                    reason: format!("checkout directory task failed: {error}"),
                })?
                .map_err(|source| IsolationError::FailClosed {
                    reason: format!("cannot create the checkout directory: {source}"),
                })?;
        }
        let added = git_stdout(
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
        let identity = match verified {
            Ok(identity) => identity,
            Err(error) => {
                undo_checkout(&dir, &store, &checkout, &branch).await;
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
                let oid = self.verify_source(&lower).await?;
                let run_id = self.create_run(&mut state, &lower, &oid).await?;
                (run_id, oid, true)
            }
        };
        let (canonical, record) = match self.add_checkout(&state, &run_id, &base_oid).await {
            Ok(added) => added,
            Err(error) => {
                if created_run && let Some(run) = state.runs.remove(&run_id) {
                    remove_tree(&run.dir).await;
                }
                return Err(error);
            }
        };
        if let Some(run) = state.runs.get_mut(&run_id) {
            run.live += 1;
        }
        state.checkouts.insert(canonical.clone(), record);
        tracing::info!(path = %canonical.display(), "git worktree isolation active");
        IsolationHandle::managed(canonical, ProvisioningTier::GitWorktree, created_at_ms)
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
        let tree = |sub: &[&str]| {
            let mut cmd = admin_git(checkout);
            cmd.arg("--git-dir")
                .arg(&record.admin)
                .arg("--work-tree")
                .arg(checkout)
                .args(sub);
            cmd
        };
        // Stage through the admin record's own index: new, changed and deleted
        // files all enter, compared against the immutable start commit.
        git_stdout(&mut tree(&["add", "-A"])).await?;
        let names = git_stdout(&mut tree(&[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            record.base_oid.as_str(),
        ]))
        .await?;
        if names.split(|b| *b == 0).any(|path| {
            path.split(|b| *b == b'/')
                .any(|part| part.eq_ignore_ascii_case(b".git"))
        }) {
            return Err(IsolationError::FailClosed {
                reason: "the change touches Git administrative paths".to_string(),
            });
        }
        let patch = git_stdout(&mut tree(&[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            record.base_oid.as_str(),
        ]))
        .await?;
        let patch = String::from_utf8(patch).map_err(|error| IsolationError::FailClosed {
            reason: format!("git diff output was not valid UTF-8: {error}"),
        })?;
        if let Some(reason) = unsupported_representation(&patch) {
            return Err(IsolationError::FailClosed {
                reason: format!("the change cannot be represented as a reviewable patch: {reason}"),
            });
        }
        Ok(UnifiedDiff::new(h.backend(), patch))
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
                reason: format!(
                    "checkout canonical root changed from {} to {}",
                    h.canonical_root().display(),
                    canonical.display()
                ),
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
            h.canonical_root(),
            &record.branch,
            &record.base_oid,
        )
        .await?;
        state.checkouts.remove(h.canonical_root());
        let last = match state.runs.get_mut(&record.run) {
            Some(run) => {
                run.live = run.live.saturating_sub(1);
                run.live == 0
            }
            None => false,
        };
        if last && let Some(run) = state.runs.remove(&record.run) {
            remove_tree(&run.dir).await;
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

/// `Some(reason)` when the patch holds something `git apply` could not
/// reproduce faithfully: a binary change (no `--binary` payload) or a gitlink.
fn unsupported_representation(patch: &str) -> Option<&'static str> {
    for line in patch.lines() {
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            return Some("binary content");
        }
        if line.starts_with("+Subproject commit ")
            || line.starts_with("-Subproject commit ")
            || line.starts_with("new file mode 160000")
            || line.starts_with("deleted file mode 160000")
        {
            return Some("a submodule/gitlink entry");
        }
    }
    None
}

/// A trusted Git invocation: [`super::hardened_git`] (no hooks, no fsmonitor,
/// no credentials, own session) plus no attributes/excludes file, no system or
/// global configuration, no prompts, no pager/external diff and no inherited
/// repository discovery variables.
fn admin_git(cwd: &Path) -> Command {
    let mut cmd = super::hardened_git(cwd);
    cmd.args([
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "core.excludesFile=/dev/null",
        "-c",
        "gc.auto=0",
    ]);
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_EXTERNAL_DIFF",
        "GIT_PAGER",
        "GIT_ASKPASS",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
    ] {
        cmd.env_remove(name);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    cmd
}

/// A trusted Git command against the run's store (no work tree).
fn store_git(dir: &Path, store: &Path) -> Command {
    let mut cmd = admin_git(dir);
    cmd.arg("--git-dir").arg(store);
    cmd
}

async fn git_stdout(cmd: &mut Command) -> Result<Vec<u8>, IsolationError> {
    let output = cmd
        .output()
        .await
        .map_err(|source| IsolationError::GitFailed {
            cmd: "git",
            cwd: PathBuf::new(),
            stderr: source.to_string(),
        })?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(IsolationError::GitFailed {
            cmd: "git",
            cwd: PathBuf::new(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

async fn seed_store(
    dir: &Path,
    store: &Path,
    source: &Path,
    oid: &str,
) -> Result<(), IsolationError> {
    git_stdout(
        admin_git(dir)
            .args(["init", "--bare", "--quiet", "--template="])
            .arg(store),
    )
    .await?;
    git_stdout(
        store_git(dir, store)
            .args(["fetch", "--quiet", "--no-tags", "--no-recurse-submodules"])
            .arg(source)
            .arg(format!("+HEAD:{BASE_REF}")),
    )
    .await?;
    let fetched =
        git_stdout(store_git(dir, store).args(["rev-parse", "--verify", BASE_REF])).await?;
    if String::from_utf8_lossy(&fetched).trim() != oid {
        return Err(refuse(
            "the repository HEAD moved while the baseline was being pinned",
        ));
    }
    Ok(())
}

/// Verify what `git worktree add` built before any tool may run: the admin
/// record names this checkout and the run's store, the start commit and the
/// per-attempt branch are as pinned, and the index is clean.
async fn verify_checkout(
    dir: &Path,
    store: &Path,
    admin: &Path,
    checkout: &Path,
    branch: &str,
    base_oid: &str,
) -> Result<(u64, u64), IsolationError> {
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
    let head = git_stdout(admin_git(dir).arg("--git-dir").arg(admin).args([
        "rev-parse",
        "--verify",
        "HEAD^{commit}",
    ]))
    .await?;
    if String::from_utf8_lossy(&head).trim() != base_oid {
        return Err(fail("the checkout is not at the pinned commit"));
    }
    let symbolic =
        git_stdout(
            admin_git(dir)
                .arg("--git-dir")
                .arg(admin)
                .args(["symbolic-ref", "-q", "HEAD"]),
        )
        .await?;
    if String::from_utf8_lossy(&symbolic).trim() != format!("refs/heads/{branch}") {
        return Err(fail("the checkout is not on its per-attempt branch"));
    }
    let status = git_stdout(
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
    file_identity(&checkout).map_err(|_| fail("the checkout identity cannot be read"))
}

/// Remove one checkout this runtime provisioned: directory (identity already
/// verified by the caller), registration, and the branch only if it still
/// points at the start commit.
async fn remove_checkout(
    dir: &Path,
    store: &Path,
    checkout: &Path,
    branch: &str,
    base_oid: &str,
) -> Result<(), IsolationError> {
    let path = checkout.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path))
        .await
        .map_err(|error| IsolationError::TeardownRefused {
            reason: format!("checkout removal task failed: {error}"),
        })?
        .map_err(|source| IsolationError::TeardownRefused {
            reason: format!(
                "checkout {} could not be removed: {source}",
                checkout.display()
            ),
        })?;
    git_stdout(store_git(dir, store).args(["worktree", "prune"]))
        .await
        .map_err(|error| IsolationError::TeardownRefused {
            reason: format!("worktree registration could not be pruned: {error}"),
        })?;
    git_stdout(
        store_git(dir, store)
            .args(["update-ref", "-d"])
            .arg(format!("refs/heads/{branch}"))
            .arg(base_oid),
    )
    .await
    .map_err(|error| IsolationError::TeardownRefused {
        reason: format!("branch {branch} was not removed (moved or missing): {error}"),
    })?;
    Ok(())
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
        tracing::warn!(%error, "rollback could not remove an unverified checkout");
    }
    let _ = git_stdout(store_git(dir, store).args(["worktree", "prune"])).await;
    let _ = git_stdout(
        store_git(dir, store)
            .args(["update-ref", "-d"])
            .arg(format!("refs/heads/{branch}")),
    )
    .await;
}

async fn remove_tree(dir: &Path) {
    let path = dir.to_path_buf();
    match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(Err(error)) => {
            tracing::warn!(path = %dir.display(), %error, "worktree run directory was not removed");
        }
        Err(error) => {
            tracing::warn!(%error, "worktree run removal task failed");
        }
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

/// Create `<root>/<name>`, take its exclusive lock and write the intent
/// record, in that order, before any repository resource exists.
fn create_run_dir(
    root: &Path,
    name: &str,
    intent: &str,
) -> Result<(PathBuf, std::fs::File), IsolationError> {
    use std::io::Write as _;

    let fail = |what: &str, source: std::io::Error| IsolationError::FailClosed {
        reason: format!("cannot {what}: {source}"),
    };
    create_private_dir(root).map_err(|e| fail("create the worktree root", e))?;
    let root = std::fs::canonicalize(root).map_err(|e| fail("resolve the worktree root", e))?;
    let dir = root.join(name);
    std::fs::create_dir(&dir).map_err(|e| fail("create the run directory", e))?;
    let mut lock = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(LOCK_FILE))
        .map_err(|e| fail("create the owner lock", e))?;
    if !try_lock_exclusive(&lock).map_err(|e| fail("lock the run", e))? {
        return Err(IsolationError::FailClosed {
            reason: "a fresh run directory was already locked".to_string(),
        });
    }
    lock.write_all(format!("{}\n", std::process::id()).as_bytes())
        .map_err(|e| fail("record the owner", e))?;
    std::fs::write(dir.join(INTENT_FILE), intent).map_err(|e| fail("record intent", e))?;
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

/// One recovery pass over the managed root.
fn reap_dead_runs(root: &Path) -> ReapReport {
    let mut report = ReapReport::default();
    let Ok(entries) = std::fs::read_dir(root) else {
        return report;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let named_run = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(RUN_PREFIX));
        let real_dir = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        if !named_run || !real_dir {
            report.ambiguous.push(path);
            continue;
        }
        let lock_path = path.join(LOCK_FILE);
        let Ok(lock) = std::fs::OpenOptions::new().read(true).open(&lock_path) else {
            // No lock file: only an entirely empty directory is positively an
            // abandoned allocation, and only an empty directory can be removed
            // by `remove_dir`.
            if std::fs::remove_dir(&path).is_ok() {
                report.removed.push(path);
            } else {
                report.ambiguous.push(path);
            }
            continue;
        };
        match try_lock_exclusive(&lock) {
            Ok(false) => report.preserved_live += 1,
            Ok(true) => {
                let intent_ok = std::fs::read_to_string(path.join(INTENT_FILE))
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .is_some_and(|value| value.get("schema") == Some(&serde_json::json!(1)));
                if !intent_ok {
                    report.ambiguous.push(path);
                } else if let Err(error) = std::fs::remove_dir_all(&path) {
                    tracing::warn!(path = %path.display(), %error, "dead worktree run was not fully removed");
                    report.ambiguous.push(path);
                } else {
                    report.removed.push(path);
                }
            }
            Err(_) => report.ambiguous.push(path),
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

    fn provider() -> (GitWorktreeIsolationProvider, tempfile::TempDir) {
        let root = tempfile::TempDir::new().unwrap();
        let provider = GitWorktreeIsolationProvider::new(root.path().join("worktrees"));
        (provider, root)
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
        let a = provider.start(repo.path()).await.unwrap();
        let b = provider.start(repo.path()).await.unwrap();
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
        assert!(!store.exists(), "the last checkout removes the run");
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
    async fn a_rewritten_git_pointer_cannot_redirect_trusted_commands() {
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
        let diff = provider.diff(&handle).await.unwrap();
        assert!(diff.diff.contains("+two"));
        assert_eq!(
            source_state(repo.path()),
            before,
            "source index and refs untouched"
        );
        provider.stop(handle).await.unwrap();
    }

    #[tokio::test]
    async fn binary_and_gitlink_changes_fail_capture_instead_of_truncating() {
        let repo = repo();
        let (provider, _root) = provider();
        let handle = provider.start(repo.path()).await.unwrap();
        std::fs::write(handle.path().join("blob.bin"), [0u8, 159, 146, 150, 0]).unwrap();
        let error = provider.diff(&handle).await.unwrap_err();
        assert!(error.to_string().contains("binary"), "{error}");
        provider.stop(handle).await.unwrap();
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
    async fn recovery_removes_only_dead_identified_runs_and_is_idempotent() {
        let repo = repo();
        let (provider, root) = provider();
        let live = provider.start(repo.path()).await.unwrap();
        let managed = root.path().join("worktrees");
        // A dead owner: intent present, lock not held by anyone.
        let dead = managed.join("run-deadbeef");
        std::fs::create_dir_all(dead.join("checkouts")).unwrap();
        std::fs::write(dead.join(LOCK_FILE), "1\n").unwrap();
        std::fs::write(dead.join(INTENT_FILE), "{\"schema\":1}").unwrap();
        // Unidentified: a run-named directory with a free lock but no intent.
        let unknown = managed.join("run-unknown");
        std::fs::create_dir_all(&unknown).unwrap();
        std::fs::write(unknown.join(LOCK_FILE), "").unwrap();
        // Unrelated entry.
        let other = managed.join("not-a-run");
        std::fs::create_dir_all(&other).unwrap();
        let other_provider = GitWorktreeIsolationProvider::new(managed.clone());
        let first = other_provider.recover().await.unwrap();
        assert_eq!(first.removed, vec![dead.clone()]);
        assert_eq!(first.preserved_live, 1, "the live run's lock is honoured");
        assert_eq!(first.ambiguous.len(), 2);
        assert!(live.path().exists());
        assert!(unknown.exists() && other.exists() && !dead.exists());
        let second = other_provider.recover().await.unwrap();
        assert!(second.removed.is_empty());
        provider.stop(live).await.unwrap();
    }
}
