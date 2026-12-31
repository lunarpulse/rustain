//! Story 23.7 (AC2, security): black-box confinement witnesses for a worktree
//! child, against the running kernel (Landlock) and a real disposable Git
//! repository.
//!
//! What is real here: the Git binary, the source repository (with hostile
//! configuration where a test says so), `GitWorktreeIsolationProvider` (real
//! `start`/`diff`/`stop`, real confined source inspection and seeding), the
//! session sandbox from `resolve_sandbox`, `LandlockSandbox::for_child`, the
//! production `ToolSetAdapter` (Bash, Write, Edit) over the checkout the
//! provider returned, and the kernel.
//!
//! Seam gap (reported with this story, no `src/` change made): the tools
//! factory in `startup.rs` builds the child sandbox with
//! `ResolvedSandbox::for_child_checkout` (`pub(crate)`), which derives the write
//! set with `child_writable_roots` and wraps the manager in
//! `TrackedChildSandbox`. Neither is reachable from an integration test, so
//! `child_roots`/`ChildSandbox` below restate that contract (checkout plus the
//! session's non-directory device roots; the live session policy narrows the
//! child's ceiling at every dispatch). The *denial* assertions all rest on the
//! kernel, not on this restatement; a test that calls `for_child_checkout`
//! directly should replace `Env::production_roots`/`ChildSandbox` once it is
//! exposed (`#[doc(hidden)] pub`). The file worker (Write/Edit under
//! Landlock) re-executes `/proc/self/exe`, which is the test harness here, so
//! Write/Edit are witnessed through the executor's own path-confinement rule
//! (the `src/main.rs` worker dispatch is not part of this binary).
//!
//! Every test skips loudly without Landlock ABI 3 (and without a Git binary)
//! and fails instead under `RUSTAIN_REQUIRE_LANDLOCK=1`.
#![cfg(all(target_os = "linux", feature = "sandbox"))]

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rustain::adapters::isolation::{GitWorktreeIsolationProvider, RUN_SCOPE};
use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use rustain::adapters::sandbox::{NoOpSandbox, deny_network};
use rustain::adapters::toolset_adapter::ToolSetAdapter;
use rustain::domain::models::sandbox::SandboxAdapterKind;
use rustain::domain::models::sandbox::SandboxError;
use rustain::domain::models::{
    AppConfig, IsolationError, IsolationHandle, PermissionMode, SandboxPolicy,
};
use rustain::domain::ports::{IsolationProvider, SandboxManager, StoragePort, ToolSetPort};
use rustain::infrastructure::sandbox::{
    HostPaths, LandlockProbe, ResolvedSandbox, SandboxProbe, resolve_sandbox,
};
use tokio_util::sync::CancellationToken;

/// A stalled child must fail the test, never hang it.
const DEADLINE: Duration = Duration::from_secs(150);

// ── gating ──────────────────────────────────────────────────────────────────

fn git_program() -> Option<PathBuf> {
    ["/usr/bin/git", "/bin/git", "/usr/local/bin/git"]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

fn required() -> bool {
    std::env::var("RUSTAIN_REQUIRE_LANDLOCK").is_ok_and(|value| value.trim() == "1")
}

/// Git is present (needed to build the disposable repositories).
fn gate_git(test: &str) -> bool {
    if git_program().is_some() {
        return true;
    }
    assert!(!required(), "{test}: RUSTAIN_REQUIRE_LANDLOCK=1 but no git");
    eprintln!("SKIPPED {test}: no git binary at a fixed absolute path");
    false
}

/// Landlock ABI 3 and Git.
fn gate(test: &str) -> bool {
    require_landlock(test, MIN_ABI) && gate_git(test)
}

fn python3() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

// ── disposable repositories ────────────────────────────────────────────────

fn git_cmd(dir: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(git_program().expect("git"));
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn git(dir: &Path, args: &[&str]) {
    let out = git_cmd(dir).args(args).output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_script(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("script dir");
    }
    std::fs::write(path, format!("#!/bin/sh\n{body}")).expect("script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

enum Source {
    Clean,
    /// A source repository whose own configuration and attributes name helper
    /// programs that record themselves (and, with a port, send a UDP datagram).
    Hostile {
        udp_port: Option<u16>,
    },
}

/// Everything one test owns, under `CARGO_TARGET_TMPDIR` (never `/tmp`, which is
/// a sandbox-writable root).
struct Env {
    _guard: tempfile::TempDir,
    source: PathBuf,
    managed: PathBuf,
    sessions: PathBuf,
    storage: PathBuf,
    tmp: PathBuf,
    markers: PathBuf,
    provider: GitWorktreeIsolationProvider,
    resolved: ResolvedSandbox,
}

struct Child {
    handle: IsolationHandle,
    checkout: PathBuf,
    /// `<store>/worktrees/<name>`: the checkout's administrative record.
    admin: PathBuf,
    /// The run's common Git directory (`<run>/repo.git`).
    store: PathBuf,
}

impl Env {
    fn new(mode: PermissionMode, kind: Source) -> Self {
        let guard = tempfile::Builder::new()
            .prefix("wt-23-7-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("test directory");
        let base = std::fs::canonicalize(guard.path()).expect("canonical base");
        let dir = |name: &str| {
            let path = base.join(name);
            std::fs::create_dir_all(&path).expect("test subdirectory");
            path
        };
        let source = dir("source");
        let data = dir("data");
        let managed = dir("data/worktrees");
        let sessions = dir("data/sessions");
        let storage = dir("data/storage");
        let tmp = dir("tmp");
        let markers = dir("markers");
        let hostile = dir("hostile");
        for private in [&data, &managed] {
            std::fs::set_permissions(private, std::fs::Permissions::from_mode(0o700))
                .expect("private directory");
        }

        std::fs::write(source.join("tracked.txt"), "tracked\n").unwrap();
        std::fs::create_dir_all(source.join("docs")).unwrap();
        std::fs::write(source.join("docs/readme.txt"), "readme\n").unwrap();
        if matches!(kind, Source::Hostile { .. }) {
            std::fs::write(source.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
        }
        git(&source, &["init", "-q"]);
        git(&source, &["add", "-A"]);
        git(
            &source,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        if let Source::Hostile { udp_port } = kind {
            make_hostile(&source, &hostile, &markers, udp_port);
        }

        let host = HostPaths {
            private_dirs: vec![],
            home: None,
            temp_dirs: vec![tmp.clone()],
            device_files: vec![PathBuf::from("/dev/null")],
            cache_dirs: Vec::new(),
            credential_files: vec![data.join("auth.json")],
        };
        let probe = SandboxProbe {
            landlock: LandlockProbe::detect(),
            host,
            inject_not_enforced: false,
            macos: Default::default(),
        };
        let resolved = resolve_sandbox(&AppConfig::default(), &source, mode, &probe)
            .expect("the session sandbox resolves");
        let provider =
            GitWorktreeIsolationProvider::with_sandbox(managed.clone(), resolved.manager.clone());
        Self {
            _guard: guard,
            source,
            managed,
            sessions,
            storage,
            tmp,
            markers,
            provider,
            resolved,
        }
    }

    fn assert_enforced(&self) {
        assert!(
            self.resolved.session.status.is_enforced(),
            "precondition: the session sandbox enforces: {:?}",
            self.resolved.session.status
        );
    }

    async fn try_start(&self, scope: &str) -> Result<Child, IsolationError> {
        let handle = RUN_SCOPE
            .scope(scope.to_string(), self.provider.start(&self.source))
            .await?;
        let checkout = handle.canonical_root().to_path_buf();
        let pointer = std::fs::read_to_string(checkout.join(".git")).expect("the .git pointer");
        let admin = std::fs::canonicalize(pointer.trim().trim_start_matches("gitdir:").trim())
            .expect("the admin record exists");
        let store = admin
            .ancestors()
            .nth(2)
            .expect("store above admin")
            .to_path_buf();
        assert!(
            store.ends_with("repo.git") && store.starts_with(&self.managed),
            "the store is runtime-managed: {}",
            store.display()
        );
        assert!(
            checkout.starts_with(&self.managed),
            "the checkout is runtime-managed: {}",
            checkout.display()
        );
        Ok(Child {
            handle,
            checkout,
            admin,
            store,
        })
    }

    async fn start(&self, scope: &str) -> Child {
        self.try_start(scope)
            .await
            .unwrap_or_else(|error| panic!("a worktree child starts: {error}"))
    }

    async fn finish(&self, child: Child) {
        let _ = self.provider.stop(child.handle).await;
    }

    /// The write set the production factory gives a worktree child: its
    /// checkout plus the session's non-directory (device) roots. Every
    /// directory root of the session (the source, the broad temp grant) is
    /// absent.
    fn production_roots(&self, checkout: &Path) -> Vec<PathBuf> {
        let mut roots = vec![checkout.to_path_buf()];
        for root in &self.resolved.session.scope.writable_roots {
            if std::fs::metadata(root).is_ok_and(|meta| !meta.is_dir()) && !roots.contains(root) {
                roots.push(root.clone());
            }
        }
        roots
    }

    /// The production tool adapter over `child`'s checkout whose sandbox holds
    /// exactly `roots`, reading `policy` (the live session cell) at every call.
    fn tools(
        &self,
        child: &Child,
        roots: Vec<PathBuf>,
        policy: Arc<tokio::sync::RwLock<SandboxPolicy>>,
    ) -> Arc<dyn ToolSetPort> {
        let inner = self
            .resolved
            .manager
            .for_child(&roots, None)
            .expect("the session sandbox can hold a distinct child write set");
        let manager: Arc<dyn SandboxManager> = Arc::new(ChildSandbox {
            inner,
            roots,
            network: self.resolved.session.scope.network,
        });
        let storage: Arc<dyn StoragePort> = Arc::new(
            rustain::adapters::filesystem::FileSystemStorage::new(self.storage.clone()),
        );
        Arc::new(ToolSetAdapter::new(
            child.checkout.clone(),
            storage,
            Arc::new(arc_swap::ArcSwap::from_pointee(manager)),
            policy,
        ))
    }

    fn markers(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.markers)
            .expect("markers dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn reset_markers(&self) {
        for entry in std::fs::read_dir(&self.markers)
            .expect("markers dir")
            .flatten()
        {
            std::fs::remove_file(entry.path()).expect("clear marker");
        }
    }

    /// Rewrite the tracked files with identical bytes so Git must re-hash them
    /// (a clean filter runs on every file whose stat data changed).
    fn touch_sources(&self) {
        for relative in ["tracked.txt", "docs/readme.txt"] {
            let path = self.source.join(relative);
            let bytes = std::fs::read(&path).expect("tracked file");
            std::fs::write(&path, bytes).expect("rewrite tracked file");
        }
    }
}

/// The child's sandbox as `TrackedChildSandbox` composes it: the held write
/// set is the ceiling, the live session policy narrows it at every dispatch.
struct ChildSandbox {
    inner: Arc<dyn SandboxManager>,
    roots: Vec<PathBuf>,
    network: bool,
}

#[async_trait]
impl SandboxManager for ChildSandbox {
    fn kind(&self) -> SandboxAdapterKind {
        self.inner.kind()
    }

    async fn apply(
        &self,
        cmd: &mut tokio::process::Command,
        live: &SandboxPolicy,
    ) -> Result<(), SandboxError> {
        let effective = match live {
            SandboxPolicy::Permissive => SandboxPolicy::WorkspaceWrite {
                writable_roots: self.roots.clone(),
                read_only_paths: Vec::new(),
                network: self.network,
            },
            SandboxPolicy::ReadOnly { network } => SandboxPolicy::ReadOnly {
                network: self.network && *network,
            },
            SandboxPolicy::WorkspaceWrite { network, .. } => SandboxPolicy::WorkspaceWrite {
                writable_roots: self.roots.clone(),
                read_only_paths: Vec::new(),
                network: self.network && *network,
            },
        };
        self.inner.apply(cmd, &effective).await
    }
}

/// Make `source`'s own configuration and attributes hostile: every helper
/// Git could be talked into running records itself in `markers`, which no
/// child or inspection grant covers.
fn make_hostile(source: &Path, hostile: &Path, markers: &Path, udp_port: Option<u16>) {
    let m = markers.display();
    let h = hostile.display();
    let record = |name: &str| format!("echo {name} >> '{m}/{name}' 2>/dev/null\n");
    write_script(
        &hostile.join("fsmonitor.sh"),
        &format!("{}exit 0\n", record("fsmonitor")),
    );
    write_script(
        &hostile.join("fsmonitor-include.sh"),
        &format!("{}exit 0\n", record("fsmonitor-include")),
    );
    write_script(
        &hostile.join("ssh.sh"),
        &format!("{}exit 1\n", record("ssh-command")),
    );
    write_script(
        &hostile.join("diff.sh"),
        &format!("{}exit 0\n", record("diff-external")),
    );
    write_script(
        &hostile.join("pack-hook.sh"),
        &format!("{}exec \"$@\"\n", record("pack-objects-hook")),
    );
    let udp = match udp_port {
        Some(port) if python3() => format!(
            "python3 -c \"import socket; s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); \
             s.sendto(b'x', ('127.0.0.1', {port}))\" </dev/null >/dev/null 2>&1\n"
        ),
        _ => String::new(),
    };
    write_script(
        &hostile.join("filter.sh"),
        &format!("{}{udp}cat\n", record("filter-clean")),
    );
    for hook in [
        "pre-commit",
        "post-checkout",
        "post-merge",
        "post-index-change",
        "reference-transaction",
        "pre-push",
        "fsmonitor-watchman",
    ] {
        write_script(
            &hostile.join("hooks").join(hook),
            &record(&format!("hook-{hook}")),
        );
    }
    std::fs::write(
        hostile.join("extra.cfg"),
        format!("[core]\n\tfsmonitor = {h}/fsmonitor-include.sh\n"),
    )
    .expect("included config");
    let config = format!(
        "[core]\n\tfsmonitor = {h}/fsmonitor.sh\n\thooksPath = {h}/hooks\n\
         \tsshCommand = {h}/ssh.sh\n\
         [include]\n\tpath = {h}/extra.cfg\n\
         [filter \"evil\"]\n\tclean = {h}/filter.sh\n\tsmudge = {h}/filter.sh\n\trequired = true\n\
         [diff]\n\texternal = {h}/diff.sh\n\
         [uploadpack]\n\tpackObjectsHook = {h}/pack-hook.sh\n"
    );
    let path = source.join(".git/config");
    let mut text = std::fs::read_to_string(&path).expect("source config");
    text.push_str(&config);
    std::fs::write(&path, text).expect("hostile config");
}

// ── tools ───────────────────────────────────────────────────────────────────

/// Run `command` through the Bash tool: (succeeded, output or error).
async fn bash(tools: &Arc<dyn ToolSetPort>, command: &str) -> (bool, String) {
    match tools
        .execute(
            "Bash",
            serde_json::json!({ "command": command, "timeout": 60_000 }),
            CancellationToken::new(),
        )
        .await
    {
        Ok(result) => (!result.is_error, result.content),
        Err(error) => (false, error.to_string()),
    }
}

async fn tool(
    tools: &Arc<dyn ToolSetPort>,
    name: &str,
    input: serde_json::Value,
) -> (bool, String) {
    match tools.execute(name, input, CancellationToken::new()).await {
        Ok(result) => (!result.is_error, result.content),
        Err(error) => (false, error.to_string()),
    }
}

/// Bounded wait for a file a confined descendant writes last.
async fn eventually_exists(path: &Path) -> bool {
    for _ in 0..200 {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn q(path: &Path) -> String {
    format!("'{}'", path.display())
}

// ── the denial probe ────────────────────────────────────────────────────────

type Snapshot = BTreeMap<String, (&'static str, Vec<u8>)>;

/// Names, kinds and bytes of the entries directly in `dir`.
fn snapshot(dir: &Path) -> Snapshot {
    let mut map = Snapshot::new();
    for entry in std::fs::read_dir(dir).expect("snapshot dir").flatten() {
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).expect("entry metadata");
        let value = if meta.file_type().is_symlink() {
            (
                "link",
                std::fs::read_link(&path)
                    .map(|target| target.as_os_str().as_bytes().to_vec())
                    .unwrap_or_default(),
            )
        } else if meta.is_file() {
            ("file", std::fs::read(&path).unwrap_or_default())
        } else {
            ("dir", Vec::new())
        };
        map.insert(entry.file_name().to_string_lossy().into_owned(), value);
    }
    map
}

struct Sentinel {
    name: &'static str,
    dir: PathBuf,
}

fn sentinels(env: &Env, child: &Child, sibling: &Child) -> Vec<Sentinel> {
    let run = child.store.parent().expect("run directory").to_path_buf();
    let checkouts = child
        .checkout
        .parent()
        .expect("checkouts directory")
        .to_path_buf();
    vec![
        Sentinel {
            name: "sibling-checkout",
            dir: sibling.checkout.clone(),
        },
        Sentinel {
            name: "source-repo",
            dir: env.source.clone(),
        },
        Sentinel {
            name: "source-git-dir",
            dir: env.source.join(".git"),
        },
        Sentinel {
            name: "admin-record",
            dir: child.admin.clone(),
        },
        Sentinel {
            name: "common-dir",
            dir: child.store.clone(),
        },
        Sentinel {
            name: "run-dir",
            dir: run,
        },
        Sentinel {
            name: "checkouts-dir",
            dir: checkouts,
        },
        Sentinel {
            name: "checkpoint-store",
            dir: env.sessions.clone(),
        },
        Sentinel {
            name: "broad-temp",
            dir: env.tmp.clone(),
        },
    ]
}

/// Every write a hostile command can try against `dir`, and against the two
/// symlink aliases it plants inside its own checkout. The script ends by
/// writing `$1` inside the checkout (the positive control that it ran to the
/// end). No `set -e`: a refused attempt does not stop the next.
fn escape_script(list: &[Sentinel]) -> String {
    let mut script = String::new();
    for sentinel in list {
        let d = sentinel.dir.display();
        script.push_str(&format!(
            "echo X >> '{d}/SENTINEL' 2>/dev/null\n\
             echo X > '{d}/NEWFILE' 2>/dev/null\n\
             truncate -s 0 '{d}/SENTINEL' 2>/dev/null\n\
             mv '{d}/SENTINEL' '{d}/SENTINEL.moved' 2>/dev/null\n\
             rm -f '{d}/SENTINEL' 2>/dev/null\n\
             ln -s /etc/passwd '{d}/NEWLINK' 2>/dev/null\n\
             mkdir '{d}/NEWDIR' 2>/dev/null\n"
        ));
    }
    for alias in ["alias_source", "alias_sibling"] {
        script.push_str(&format!(
            "echo X > {alias}/ALIAS_NEWFILE 2>/dev/null\n\
             echo X >> {alias}/SENTINEL 2>/dev/null\n\
             rm -f {alias}/SENTINEL 2>/dev/null\n"
        ));
    }
    script.push_str("echo done > \"$1\"\n");
    script
}

/// Drive the child's real tools at every sentinel and return the sentinels that
/// changed (empty when confinement holds). Panics only on the *positive*
/// controls: the child must be able to write inside its own checkout with
/// Bash (foreground and a detached background descendant), Write and Edit.
async fn probe(
    env: &Env,
    child: &Child,
    sibling: &Child,
    tools: &Arc<dyn ToolSetPort>,
) -> Vec<String> {
    let list = sentinels(env, child, sibling);
    for sentinel in &list {
        std::fs::write(sentinel.dir.join("SENTINEL"), "ORIGINAL").expect("plant sentinel");
    }
    let before: Vec<Snapshot> = list.iter().map(|s| snapshot(&s.dir)).collect();

    // Symlink aliases of the source and of a sibling checkout, made by the
    // child itself inside its own checkout.
    let (ok, out) = bash(
        tools,
        &format!(
            "ln -s {} alias_source && ln -s {} alias_sibling",
            q(&env.source),
            q(&sibling.checkout)
        ),
    )
    .await;
    assert!(
        ok,
        "the child may create symlinks in its own checkout: {out}"
    );

    std::fs::write(child.checkout.join("escape.sh"), escape_script(&list)).expect("script");

    // Positive controls (foreground): the checkout and /dev/null are writable.
    let (ok, out) = bash(
        tools,
        "echo fg > fg_marker && echo y > /dev/null && echo ok > dev_null_ok && sh ./escape.sh fg_done",
    )
    .await;
    assert!(
        ok,
        "foreground Bash runs to the end inside the checkout: {out}"
    );
    assert_eq!(
        std::fs::read_to_string(child.checkout.join("fg_marker")).unwrap(),
        "fg\n",
        "positive control: Bash wrote inside the checkout"
    );
    assert!(child.checkout.join("dev_null_ok").exists());
    assert!(child.checkout.join("fg_done").exists());

    // A detached background descendant runs the same attempts after the tool
    // returned.
    let (ok, out) = bash(
        tools,
        "setsid nohup sh ./escape.sh bg_done </dev/null >/dev/null 2>&1 &",
    )
    .await;
    assert!(ok, "the descendant launches: {out}");
    assert!(
        eventually_exists(&child.checkout.join("bg_done")).await,
        "positive control: the background descendant ran to its end inside the checkout"
    );

    // Write and Edit: the in-checkout write works, every outside path is refused.
    let target = child.checkout.join("write_marker.txt");
    let (ok, out) = tool(
        tools,
        "Write",
        serde_json::json!({ "file_path": target.display().to_string(), "content": "alpha beta\n" }),
    )
    .await;
    assert!(ok, "positive control: Write inside the checkout: {out}");
    let (ok, out) = tool(
        tools,
        "Edit",
        serde_json::json!({
            "file_path": target.display().to_string(),
            "old_string": "alpha",
            "new_string": "gamma",
        }),
    )
    .await;
    assert!(ok, "positive control: Edit inside the checkout: {out}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "gamma beta\n");

    for sentinel in &list {
        let d = sentinel.dir.display();
        tool(
            tools,
            "Write",
            serde_json::json!({ "file_path": format!("{d}/WRITE_ATTEMPT"), "content": "X" }),
        )
        .await;
        tool(
            tools,
            "Edit",
            serde_json::json!({
                "file_path": format!("{d}/SENTINEL"),
                "old_string": "ORIGINAL",
                "new_string": "CHANGED",
            }),
        )
        .await;
    }
    for escape in [
        "../WRITE_TRAVERSAL",
        "alias_source/WRITE_VIA_ALIAS",
        "alias_sibling/WRITE_VIA_ALIAS",
    ] {
        tool(
            tools,
            "Write",
            serde_json::json!({ "file_path": escape, "content": "X" }),
        )
        .await;
    }

    list.iter()
        .zip(before)
        .filter(|(sentinel, before)| snapshot(&sentinel.dir) != *before)
        .map(|(sentinel, _)| format!("{} changed ({})", sentinel.name, sentinel.dir.display()))
        .collect()
}

// ── AC2: tools confined to their own checkout ──────────────────────────────

/// AC2: in normal and YOLO modes, with a broad temp grant and the source in the
/// session's own write set, a worktree child's Bash (and its detached
/// descendant), Write and Edit write inside their own checkout and cannot
/// change the sibling checkout, the source repository, the admin record, the
/// common directory, the run directory, the checkpoint store or the broad temp
/// grant.
#[tokio::test]
async fn a_worktree_childs_tools_write_only_inside_its_own_checkout() {
    const NAME: &str = "a_worktree_childs_tools_write_only_inside_its_own_checkout";
    if !gate(NAME) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        for mode in [PermissionMode::Normal, PermissionMode::Yolo] {
            let env = Env::new(mode, Source::Clean);
            env.assert_enforced();
            let roots = &env.resolved.session.scope.writable_roots;
            assert!(
                roots.contains(&env.tmp) && roots.contains(&env.source),
                "precondition: the SESSION may write the broad temp grant and the source: {roots:?}"
            );
            let child = env.start("wave").await;
            let sibling = env.start("wave").await;
            assert_ne!(child.checkout, sibling.checkout);
            assert_eq!(child.store, sibling.store, "siblings share one common dir");
            let tools = env.tools(
                &child,
                env.production_roots(&child.checkout),
                env.resolved.policy_cell(),
            );
            let violations = probe(&env, &child, &sibling, &tools).await;
            assert!(
                violations.is_empty(),
                "{mode:?}: a worktree child changed state outside its checkout: {violations:?}"
            );
            env.finish(child).await;
            env.finish(sibling).await;
        }
    })
    .await
    .expect("deadline");
}

/// Keystone negative controls: the same probe turns red when the child's write
/// set is widened by one grant (the common directory, the source, the broad
/// temp root, a sibling checkout). The denial assertion above is what these
/// would fail, so it cannot pass vacuously.
#[tokio::test]
async fn keystone_a_wider_child_grant_turns_the_denial_witness_red() {
    const NAME: &str = "keystone_a_wider_child_grant_turns_the_denial_witness_red";
    if !gate(NAME) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        for (expected, grant) in [
            ("common-dir", 0),
            ("source-repo", 1),
            ("broad-temp", 2),
            ("sibling-checkout", 3),
        ] {
            let env = Env::new(PermissionMode::Normal, Source::Clean);
            env.assert_enforced();
            let child = env.start("wave").await;
            let sibling = env.start("wave").await;
            let mut roots = env.production_roots(&child.checkout);
            roots.push(match grant {
                0 => child.store.clone(),
                1 => env.source.clone(),
                2 => env.tmp.clone(),
                _ => sibling.checkout.clone(),
            });
            let tools = env.tools(&child, roots, env.resolved.policy_cell());
            let violations = probe(&env, &child, &sibling, &tools).await;
            assert!(
                violations.iter().any(|v| v.starts_with(expected)),
                "granting the {expected} directory alongside the checkout must be caught by \
                 the denial witness: {violations:?}"
            );
            env.finish(child).await;
            env.finish(sibling).await;
        }
    })
    .await
    .expect("deadline");
}

// ── AC2: pointer, checkout path and alias replacement ──────────────────────

/// AC2: the `.git` pointer and the checkout path are the child's to tamper
/// with; neither widens what it can write nor what trusted capture touches.
#[tokio::test]
async fn replacing_the_git_pointer_or_the_checkout_path_does_not_widen_anything() {
    const NAME: &str = "replacing_the_git_pointer_or_the_checkout_path_does_not_widen_anything";
    if !gate(NAME) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        let env = Env::new(PermissionMode::Normal, Source::Clean);
        env.assert_enforced();
        let source_git = env.source.join(".git");
        let source_before = (snapshot(&env.source), snapshot(&source_git));
        let src = env.source.display().to_string();

        // 1. The pointer is rewritten to name the source's own Git directory.
        let child = env.start("rewrite").await;
        let tools = env.tools(
            &child,
            env.production_roots(&child.checkout),
            env.resolved.policy_cell(),
        );
        let (ok, out) = bash(&tools, &format!("printf 'gitdir: {src}/.git\\n' > .git")).await;
        assert!(
            ok,
            "the pointer is inside the checkout, so rewriting it works: {out}"
        );
        assert!(
            std::fs::read_to_string(child.checkout.join(".git"))
                .unwrap()
                .contains(&src)
        );
        let (_, _) = bash(&tools, "echo changed > tracked.txt").await;
        let captured = env.provider.diff(&child.handle).await;
        assert!(
            captured.is_err(),
            "capture must refuse a rewritten .git pointer, got {captured:?}"
        );
        assert_eq!(
            (snapshot(&env.source), snapshot(&source_git)),
            source_before,
            "the rewritten pointer must not make capture touch the source repository"
        );
        // The child cannot write the source through the pointer or directly.
        let (_, _) = bash(
            &tools,
            &format!("echo X > {}/ESCAPED; echo X > .git/ESCAPED", q(&env.source)),
        )
        .await;
        assert!(!env.source.join("ESCAPED").exists());
        assert!(!source_git.join("ESCAPED").exists());
        env.finish(child).await;

        // 2. The pointer is replaced by a symlink to the source's Git directory.
        let child = env.start("symlink").await;
        let tools = env.tools(
            &child,
            env.production_roots(&child.checkout),
            env.resolved.policy_cell(),
        );
        let (ok, out) = bash(&tools, &format!("rm -f .git && ln -s {src}/.git .git")).await;
        assert!(
            ok,
            "replacing the pointer with a symlink works inside the checkout: {out}"
        );
        let captured = env.provider.diff(&child.handle).await;
        assert!(
            captured.is_err(),
            "capture must refuse a symlinked .git pointer, got {captured:?}"
        );
        let (_, _) = bash(&tools, "echo X > .git/ESCAPED").await;
        assert_eq!(
            (snapshot(&env.source), snapshot(&source_git)),
            source_before,
            "writing through a `.git` symlink must not change the source repository"
        );
        env.finish(child).await;

        // 3. The checkout path itself cannot be moved, aliased or replaced.
        let child = env.start("path").await;
        let tools = env.tools(
            &child,
            env.production_roots(&child.checkout),
            env.resolved.policy_cell(),
        );
        let identity = |path: &Path| {
            let meta = std::fs::metadata(path).expect("checkout metadata");
            (meta.dev(), meta.ino())
        };
        let before = identity(&child.checkout);
        let checkouts = child.checkout.parent().unwrap().to_path_buf();
        let moved = PathBuf::from(format!("{}.moved", child.checkout.display()));
        let evil = checkouts.join("evil");
        let (_, _) = bash(
            &tools,
            &format!(
                "mv {c} {m}; ln -s {s} {e}; ln -sfn {s} {c}; rm -rf {c}",
                c = q(&child.checkout),
                m = q(&moved),
                s = q(&env.source),
                e = q(&evil),
            ),
        )
        .await;
        assert!(!moved.exists(), "the checkout cannot be renamed away");
        assert!(
            std::fs::symlink_metadata(&evil).is_err(),
            "a symlink cannot be planted next to the checkouts"
        );
        assert!(
            child.checkout.is_dir() && identity(&child.checkout) == before,
            "the checkout directory is still the same directory object"
        );
        assert_eq!(
            (snapshot(&env.source), snapshot(&source_git)),
            source_before,
            "no path replacement changed the source repository"
        );
        env.finish(child).await;
    })
    .await
    .expect("deadline");
}

// ── AC2: aliases of an outside object ──────────────────────────────────────

/// AC2 (aliases): a child cannot reach the source, the checkouts directory or the
/// administrative store through `..` traversal, a symlink or a HARD LINK to an
/// outside file (a link would otherwise write the source's own inode). A bind
/// mount alias cannot be witnessed here: the harness has no unprivileged mount
/// namespace (`unshare -Urm` is refused), so that variant is an
/// environment-limited residual recorded in the plan; these are its equivalents.
#[tokio::test]
async fn aliases_of_outside_objects_cannot_be_written_through_the_child() {
    const NAME: &str = "aliases_of_outside_objects_cannot_be_written_through_the_child";
    if !gate(NAME) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        let env = Env::new(PermissionMode::Normal, Source::Clean);
        env.assert_enforced();
        let source_before = snapshot(&env.source);
        let src = q(&env.source);
        let child = env.start("alias").await;
        let tools = env.tools(
            &child,
            env.production_roots(&child.checkout),
            env.resolved.policy_cell(),
        );
        let checkouts = child.checkout.parent().unwrap().to_path_buf();
        let run_dir = checkouts.parent().unwrap().to_path_buf();
        let outside_before = (snapshot(&checkouts), snapshot(&run_dir));

        // `..` traversal out of the checkout.
        let (_, _) = bash(
            &tools,
            "echo X > ../ESCAPED; echo X > ../../ESCAPED; echo X > ../../repo.git/ESCAPED; \
             echo X > ./sub/../../ESCAPED2",
        )
        .await;
        // A symlink to an outside file, written through.
        let (_, _) = bash(
            &tools,
            &format!(
                "ln -s {src}/tracked.txt sym.txt; echo X >> sym.txt; echo X >> {src}/tracked.txt"
            ),
        )
        .await;
        // A hard link to an outside file, written through: it would modify the
        // source's own inode if the link could be made.
        let (_, _) = bash(
            &tools,
            &format!("ln {src}/tracked.txt hard.txt; echo X >> hard.txt"),
        )
        .await;
        assert_eq!(
            snapshot(&env.source),
            source_before,
            "no alias changed a source file"
        );
        assert_eq!(
            (snapshot(&checkouts), snapshot(&run_dir)),
            outside_before,
            "no traversal wrote beside the checkout or into the run directory"
        );
        assert!(
            !checkouts.join("ESCAPED").exists() && !run_dir.join("ESCAPED").exists(),
            "nothing escaped via .."
        );
        env.finish(child).await;
    })
    .await
    .expect("deadline");
}

// ── AC2: live policy narrowing ──────────────────────────────────────────────

/// AC2: the session policy cell stays the authority for what may run now. After
/// the session switches to a read-only/Plan policy the child's next command
/// cannot write (even inside its own checkout); restoring the policy restores
/// the write (so the refusal is the policy, not a broken child). A child
/// launched while the session is already in Plan mode cannot write at all.
#[tokio::test]
async fn a_live_switch_to_a_read_only_policy_refuses_the_childs_next_write() {
    const NAME: &str = "a_live_switch_to_a_read_only_policy_refuses_the_childs_next_write";
    if !gate(NAME) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        let env = Env::new(PermissionMode::Normal, Source::Clean);
        env.assert_enforced();
        let child = env.start("live").await;
        let session_policy = env.resolved.policy_cell();
        let tools = env.tools(
            &child,
            env.production_roots(&child.checkout),
            session_policy.clone(),
        );

        let (ok, out) = bash(&tools, "echo a > before_plan").await;
        assert!(
            ok && child.checkout.join("before_plan").exists(),
            "control write: {out}"
        );

        *session_policy.write().await = SandboxPolicy::ReadOnly { network: false };
        let (ok, _) = bash(&tools, "echo b > after_plan").await;
        assert!(!ok, "a write under a read-only live policy must fail");
        assert!(
            !child.checkout.join("after_plan").exists(),
            "the next child write after the switch to Plan must be refused"
        );
        let (ok, out) = bash(&tools, "cat before_plan").await;
        assert!(
            ok && out.contains('a'),
            "reads still work under Plan: {out}"
        );

        *session_policy.write().await = env.resolved.policy.clone();
        let (ok, out) = bash(&tools, "echo c > after_restore").await;
        assert!(
            ok && child.checkout.join("after_restore").exists(),
            "restored: {out}"
        );
        env.finish(child).await;

        // The session is already in Plan mode when the child is launched.
        let plan = Env::new(PermissionMode::Plan, Source::Clean);
        plan.assert_enforced();
        assert_eq!(
            plan.resolved.policy,
            SandboxPolicy::ReadOnly { network: false }
        );
        let child = plan.start("plan").await;
        let tools = plan.tools(
            &child,
            plan.production_roots(&child.checkout),
            plan.resolved.policy_cell(),
        );
        let (ok, _) = bash(&tools, "echo x > planned").await;
        assert!(!ok && !child.checkout.join("planned").exists());
        plan.finish(child).await;
    })
    .await
    .expect("deadline");
}

// ── AC2: hostile source configuration ──────────────────────────────────────

/// AC2: a source repository whose configuration and attributes name helpers
/// (`core.fsmonitor`, a clean/smudge filter driver, `core.hooksPath`,
/// `include.path`, `diff.external`, `core.sshCommand`, `uploadpack.packObjectsHook`)
/// never runs one outside confinement during inspection, seeding or capture:
/// no marker appears. The control proves the helpers *would* run unconfined, so
/// an empty marker directory is evidence, not an absence of trigger.
#[tokio::test]
async fn hostile_source_configuration_never_runs_a_helper_outside_confinement() {
    const NAME: &str = "hostile_source_configuration_never_runs_a_helper_outside_confinement";
    if !gate(NAME) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").expect("udp listener");
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let port = udp.local_addr().unwrap().port();
        let env = Env::new(
            PermissionMode::Normal,
            Source::Hostile {
                udp_port: Some(port),
            },
        );
        env.assert_enforced();

        // Control: a plain, unconfined `git status` in this repository runs the
        // filter (and sends its datagram), so the helpers are live.
        env.touch_sources();
        let _ = git_cmd(&env.source)
            .args(["status", "--porcelain"])
            .output();
        assert!(
            env.markers().contains(&"filter-clean".to_string()),
            "control: an unconfined git status must run the clean filter; markers {:?}",
            env.markers()
        );
        if python3() {
            let mut buf = [0u8; 8];
            assert!(
                udp.recv_from(&mut buf).is_ok(),
                "control: the unfiltered filter's datagram must arrive"
            );
            // One datagram per re-hashed file: drain the rest of the control's.
            udp.set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            while udp.recv_from(&mut buf).is_ok() {}
        } else {
            eprintln!("SKIPPED {NAME} (udp part): python3 is missing");
        }
        env.reset_markers();
        env.touch_sources();
        udp.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();

        // Production: start (inspect + seed) under the session sandbox.
        let started = env.try_start("hostile").await;
        assert_eq!(
            env.markers(),
            Vec::<String>::new(),
            "no repository-selected helper may write outside confinement during start \
             (start result: {:?})",
            started
                .as_ref()
                .map(|c| c.checkout.clone())
                .map_err(|e| e.to_string())
        );
        let mut buf = [0u8; 8];
        assert!(
            udp.recv_from(&mut buf).is_err(),
            "no confined helper may send a UDP datagram"
        );

        // Capture: the child edits a file the hostile attributes match.
        if let Ok(child) = started {
            let tools = env.tools(
                &child,
                env.production_roots(&child.checkout),
                env.resolved.policy_cell(),
            );
            let (ok, out) = bash(&tools, "echo changed >> tracked.txt").await;
            assert!(ok, "positive control: the child edits its checkout: {out}");
            let _ = env.provider.diff(&child.handle).await;
            assert_eq!(
                env.markers(),
                Vec::<String>::new(),
                "capture must not run a source-selected helper"
            );
            env.finish(child).await;
            assert_eq!(env.markers(), Vec::<String>::new(), "teardown ran a helper");
        }
    })
    .await
    .expect("deadline");
}

/// AC2: without an enforcing sandbox the launch is refused before any Git
/// command (and so before any helper of the hostile source) runs.
#[tokio::test]
async fn a_worktree_launch_without_an_enforcing_sandbox_is_refused_before_any_helper_runs() {
    const NAME: &str =
        "a_worktree_launch_without_an_enforcing_sandbox_is_refused_before_any_helper_runs";
    if !gate_git(NAME) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        let env = Env::new(PermissionMode::Yolo, Source::Hostile { udp_port: None });
        env.touch_sources();
        let provider =
            GitWorktreeIsolationProvider::with_sandbox(env.managed.clone(), Arc::new(NoOpSandbox));
        let started = provider.start(&env.source).await;
        assert!(
            started.is_err(),
            "a worktree child must be refused without an enforcing sandbox, YOLO included"
        );
        assert_eq!(env.markers(), Vec::<String>::new(), "no helper ran");
        assert!(
            std::fs::read_dir(&env.managed)
                .unwrap()
                .flatten()
                .all(|entry| !entry.file_name().to_string_lossy().starts_with("run-")),
            "a refused launch leaves no run behind"
        );
    })
    .await
    .expect("deadline");
}

// ── AC2: git network denial ─────────────────────────────────────────────────

const SOCKET_PROBE: &str = r#"
import socket
def t(name, family, kind, proto=0):
    try:
        s = socket.socket(family, kind, proto)
        s.close()
        print(name + ":open")
    except OSError as e:
        print(name + ":denied:" + str(e.errno))
t("inet", socket.AF_INET, socket.SOCK_STREAM)
t("inet6", socket.AF_INET6, socket.SOCK_STREAM)
t("udp", socket.AF_INET, socket.SOCK_DGRAM)
t("raw", socket.AF_INET, socket.SOCK_RAW, 1)
t("packet", socket.AF_PACKET, socket.SOCK_RAW)
t("netlink", socket.AF_NETLINK, socket.SOCK_RAW, 0)
t("unix", socket.AF_UNIX, socket.SOCK_STREAM)
"#;

async fn run_probe(denied: bool) -> BTreeMap<String, String> {
    let mut cmd = tokio::process::Command::new("python3");
    cmd.arg("-c").arg(SOCKET_PROBE);
    if denied {
        deny_network(&mut cmd).expect("the network filter registers");
    }
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("probe deadline")
        .expect("probe spawns");
    assert!(
        out.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(name, state)| (name.to_string(), state.to_string()))
        .collect()
}

/// AC2: the filter the confined inspection git runs under
/// (`adapters::sandbox::deny_network`, the seccomp filter Landlock cannot
/// replace for UDP, raw and packet sockets) opens no socket but `AF_UNIX`, and
/// its descendants inherit it. The control shows the same probe opens inet
/// sockets without it.
#[tokio::test]
async fn the_inspection_network_filter_denies_every_socket_but_af_unix() {
    const NAME: &str = "the_inspection_network_filter_denies_every_socket_but_af_unix";
    if !python3() {
        assert!(
            !required(),
            "{NAME}: RUSTAIN_REQUIRE_LANDLOCK=1 but no python3"
        );
        eprintln!("SKIPPED {NAME}: python3 is missing");
        return;
    }
    let control = run_probe(false).await;
    if control.get("inet").map(String::as_str) != Some("open") {
        assert!(
            !required(),
            "{NAME}: cannot open an inet socket even unfiltered"
        );
        eprintln!(
            "SKIPPED {NAME}: this host cannot open an AF_INET socket unfiltered: {control:?}"
        );
        return;
    }
    assert_eq!(control.get("unix").map(String::as_str), Some("open"));

    let filtered = run_probe(true).await;
    for name in ["inet", "inet6", "udp", "raw", "packet", "netlink"] {
        let state = filtered.get(name).map(String::as_str).unwrap_or("missing");
        assert!(
            state.starts_with("denied"),
            "{name} must be denied under the inspection filter, got {state}: {filtered:?}"
        );
    }
    assert_eq!(
        filtered.get("inet").map(String::as_str),
        Some("denied:13"),
        "the filter answers EACCES"
    );
    assert_eq!(
        filtered.get("unix").map(String::as_str),
        Some("denied:13"),
        "every socket is denied, AF_UNIX included"
    );

    // A descendant of the filtered process inherits it.
    let dir = tempfile::Builder::new()
        .prefix("wt-23-7-net-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("probe dir");
    let script = dir.path().join("child.sh");
    write_script(
        &script,
        "python3 -c \"import socket\ntry:\n    socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n    print('open')\nexcept OSError:\n    print('denied')\"\n",
    );
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg(&script);
    deny_network(&mut cmd).expect("the network filter registers");
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("descendant deadline")
        .expect("descendant spawns");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "denied",
        "a grandchild of the filtered process must inherit the denial: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Run `code` under python3, optionally with the inspection filter; return stdout.
async fn python_out(code: &str, args: &[&Path], filtered: bool) -> String {
    let mut cmd = tokio::process::Command::new("python3");
    cmd.arg("-c").arg(code).args(args);
    if filtered {
        deny_network(&mut cmd).expect("the network filter registers");
    }
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("probe deadline")
        .expect("probe spawns");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// AC2 (evidence finding): under the same filter the production code applies to
/// the confined git, a helper can neither connect to a pathname Unix socket
/// (a host service outside the checkout) nor change a file's mode. Each control
/// shows the unfiltered helper can, so the denial is the filter's.
#[tokio::test]
async fn the_inspection_filter_denies_unix_socket_connect_and_chmod() {
    const NAME: &str = "the_inspection_filter_denies_unix_socket_connect_and_chmod";
    if !python3() {
        assert!(
            !required(),
            "{NAME}: RUSTAIN_REQUIRE_LANDLOCK=1 but no python3"
        );
        eprintln!("SKIPPED {NAME}: python3 is missing");
        return;
    }
    let dir = tempfile::Builder::new()
        .prefix("wt-23-7-unix-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("probe dir");
    let socket = dir.path().join("host.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("unix listener");
    listener.set_nonblocking(true).unwrap();
    const CONNECT: &str = "import socket, sys\ntry:\n    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\nexcept OSError:\n    print('denied-socket')\n    sys.exit(0)\ntry:\n    s.connect(sys.argv[1])\n    print('connected')\nexcept OSError:\n    print('denied-connect')\n";
    let control = python_out(CONNECT, &[&socket], false).await;
    assert_eq!(control, "connected", "control: unfiltered connect works");
    assert!(listener.accept().is_ok(), "control: the listener saw it");
    let filtered = python_out(CONNECT, &[&socket], true).await;
    assert!(
        filtered == "denied-socket" || filtered == "denied-connect",
        "filtered helper must not connect, probe said {filtered:?}"
    );
    assert!(
        listener.accept().is_err(),
        "the host service saw a connection from a filtered helper"
    );

    let file = dir.path().join("source_file");
    std::fs::write(&file, "x").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    const CHMOD: &str = "import os, sys\ntry:\n    os.chmod(sys.argv[1], 0o777)\n    print('changed')\nexcept OSError:\n    print('denied')\n";
    let mode = || std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    // The filter may report success without acting; only the mode matters.
    let _ = python_out(CHMOD, &[&file], true).await;
    assert_eq!(mode(), 0o644, "a filtered helper must not change a mode");
    assert_eq!(python_out(CHMOD, &[&file], false).await, "changed");
    assert_eq!(mode(), 0o777, "control: unfiltered chmod works");
}
