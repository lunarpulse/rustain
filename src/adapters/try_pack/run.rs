//! The try-it pack's owned run (story 26.7, slice 2): one launcher, one closed relay and
//! one isolated rustain per named actor, on one machine, started with no privilege and
//! removed again without touching anything the run did not make.
//!
//! [`OwnedRun::start`] does the whole preflight before it creates anything: not root,
//! Linux in a build with the relay server and the peer transport, a runtime directory this
//! account can trust on a local file system, and actor names that fit a Unix socket path.
//! Then it makes one `0700` directory and, inside it, the run's relay directory (through
//! `pair_local::start`, the same registrar, publisher and closed relay `relay pair-local`
//! runs) and one `ActorHome` per actor: its own `HOME`, XDG directories, data and config
//! directory, workspace and temporary directory. Every actor's daemon is an owned child
//! that joined the run (`--pair-local-run`, `--pair-local-ca-fd`) with an environment
//! built from an allowlist, never inherited. The run is ready when every daemon has
//! written its own record inside its own home and bound its own socket there.
//!
//! Actors are data. The run holds a list keyed by name; nothing here knows `hq` or `srv`.
//!
//! # How it ends
//!
//! The run ends by return (`OwnedRun::shutdown` or drop), by error at any step, by a
//! panic that unwinds, and by SIGINT, SIGTERM, SIGHUP or SIGQUIT, which are observed from
//! the first step to the last (`Stop`, [`RunRefusal::Interrupted`]). Teardown has one order
//! and one bound: each live direct child's process group gets SIGTERM, last started first;
//! whatever is still there after [`RunSpec::stop_timeout`] gets SIGKILL, with the rest of
//! that child's process group; then the relay, publisher and registrar stop; then the one
//! directory this run created is removed, by device and inode, never by name. Only
//! children this run spawned are ever signalled, and a child that is already gone never
//! is. What ends is the direct children and their process groups: a process a daemon
//! starts in a session of its own (a tool child, an MCP server) is in neither, and is not
//! covered.
//!
//! A direct child also carries `PR_SET_PDEATHSIG(SIGKILL)`: a launcher that is killed
//! leaves no running daemon (and the same gap for sessions of their own). A SIGKILLed
//! launcher, or a panic in a build that aborts on panic, leaves
//! its `0700` directory behind on purpose: nothing cleans it up automatically, because
//! deleting "old runs" by name could touch another run. Its name says whose it was.
//!
//! # What a caller must do
//!
//! `PDEATHSIG` fires when the thread that forked ends, so [`OwnedRun::start`] must be
//! awaited on the process's main thread (for example the future given to `block_on` in
//! `main`), never inside `tokio::spawn`, `spawn_blocking` or a worker that may retire.
//! On another thread the start fails at "starting the daemon" and everything made is
//! removed.

use std::path::PathBuf;
use std::time::Duration;

/// What a run is asked to start.
#[derive(Debug, Clone)]
pub struct RunSpec {
    /// The rustain executable every actor's daemon is started from (absolute).
    pub binary: PathBuf,
    /// The actors, by name: one to eight lowercase letters or digits, starting with a
    /// letter, each once.
    pub actors: Vec<String>,
    /// The actor whose identity the run lets mint pairing links (it must be one of
    /// `actors`).
    pub issuer: String,
    /// The directory the run's own directory is made in. `None` reads `XDG_RUNTIME_DIR`
    /// and then `/run/user/<uid>`; there is no fallback to a temporary directory, because
    /// the product refuses a configuration where a tool of the run could write it.
    pub runtime_root: Option<PathBuf>,
    /// How long every daemon has to become ready.
    pub ready_timeout: Duration,
    /// How long teardown waits for a graceful stop before it kills.
    pub stop_timeout: Duration,
    /// Where the closed relay reports the keys it refuses; `None` is stderr.
    pub refusals: Option<RefusalSink>,
    /// Files written into an actor's workspace before its daemon starts.
    pub seed: Vec<SeedFile>,
    /// The model endpoint and key each named actor's processes are given (a run's own
    /// scripted provider); an actor with no entry has none.
    pub provider: Vec<ProviderEnv>,
    /// Files written into every actor's own configuration directory, from the endpoint
    /// identities of all the actors, before any daemon starts.
    pub config: Option<ConfigSeed>,
}

/// The model endpoint and key of one actor of a run. The key is only ever the run's own
/// random one, and is never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderEnv {
    /// The actor.
    pub actor: String,
    /// `ANTHROPIC_BASE_URL`.
    pub base_url: String,
    /// `ANTHROPIC_API_KEY`.
    pub key: String,
}

impl std::fmt::Debug for ProviderEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderEnv")
            .field("actor", &self.actor)
            .field("base_url", &self.base_url)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// What an actor's configuration directory is given: `(path under it, contents)`, for the
/// actor named first, from every actor's `(name, endpoint public key in hex)`.
type ConfigFiles = dyn Fn(&str, &[(String, String)]) -> Vec<(PathBuf, String)> + Send + Sync;

/// Files for each actor's own configuration directory (a profile that opts in to the peer
/// conversation, keyed by the peers' identities, which exist before any daemon does).
#[derive(Clone)]
pub struct ConfigSeed(std::sync::Arc<ConfigFiles>);

impl ConfigSeed {
    /// A seed that asks `files` what to write for each actor.
    #[must_use]
    pub fn new(
        files: impl Fn(&str, &[(String, String)]) -> Vec<(PathBuf, String)> + Send + Sync + 'static,
    ) -> Self {
        Self(std::sync::Arc::new(files))
    }
}

impl std::fmt::Debug for ConfigSeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConfigSeed")
    }
}

/// Where a run's relay says which key it refused, one detail per second and a count of
/// the rest. The line carries the refused peer's identifier, never a secret.
#[derive(Clone)]
pub struct RefusalSink(std::sync::Arc<dyn Fn(&str) + Send + Sync>);

impl RefusalSink {
    /// A sink that calls `sink` with each reported line.
    #[must_use]
    pub fn new(sink: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(sink))
    }
}

impl std::fmt::Debug for RefusalSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RefusalSink")
    }
}

/// A file the run puts into an actor's workspace before its daemon starts (a peer
/// roster that asks for the listener, a profile). The path is relative and has no `..`;
/// the file is created `0600` and never replaces another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedFile {
    /// The actor whose workspace gets the file.
    pub actor: String,
    /// The path under that workspace.
    pub path: PathBuf,
    /// What the file holds.
    pub contents: String,
}

impl RunSpec {
    /// The default bound on readiness.
    pub const READY_TIMEOUT: Duration = Duration::from_secs(60);
    /// The default bound on a graceful stop.
    pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

    /// A spec with the default runtime directory and bounds.
    #[must_use]
    pub fn new(binary: impl Into<PathBuf>, actors: &[&str], issuer: &str) -> Self {
        Self {
            binary: binary.into(),
            actors: actors.iter().map(|name| (*name).to_owned()).collect(),
            issuer: issuer.to_owned(),
            runtime_root: None,
            ready_timeout: Self::READY_TIMEOUT,
            stop_timeout: Self::STOP_TIMEOUT,
            refusals: None,
            seed: Vec::new(),
            provider: Vec::new(),
            config: None,
        }
    }
}

/// The two variables that point an actor's model at the run's own scripted provider.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub(super) fn provider_environment(provider: Option<&ProviderEnv>) -> Vec<(&'static str, String)> {
    provider.map_or_else(Vec::new, |provider| {
        vec![
            ("ANTHROPIC_BASE_URL", provider.base_url.clone()),
            ("ANTHROPIC_API_KEY", provider.key.clone()),
        ]
    })
}

/// The step a run was in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartStep {
    /// Setting up signal handling.
    Preflight,
    /// Making the run's directory.
    Directory,
    /// Making one actor's home.
    Home(String),
    /// Creating one actor's identity.
    Identity(String),
    /// Starting the registrar, the publisher and the closed relay.
    Relay,
    /// Starting one actor's daemon.
    Start(String),
    /// Waiting for one actor's daemon.
    Ready(String),
    /// Waiting for the daemons.
    Daemons,
}

impl StartStep {
    /// What the run was doing, as one clause.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Preflight => "checking the host".to_owned(),
            Self::Directory => "making the run directory".to_owned(),
            Self::Home(actor) => format!("preparing the home of {actor}"),
            Self::Identity(actor) => format!("creating the identity of {actor}"),
            Self::Relay => "starting the registrar, the publisher and the relay".to_owned(),
            Self::Start(actor) => format!("starting the daemon of {actor}"),
            Self::Ready(actor) => format!("waiting for the daemon of {actor}"),
            Self::Daemons => "waiting for the daemons".to_owned(),
        }
    }
}

/// Why a run was refused or ended before it was ready. Every statement says whether
/// anything was started; none carries a secret, an environment value or a log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRefusal {
    /// Not Linux, or a build without the relay server and the peer transport.
    Unsupported,
    /// Run as root.
    Privileged,
    /// The host cannot run it (a kernel without `close_range`).
    Host(String),
    /// The spec is not valid.
    Spec(String),
    /// The runtime directory cannot be trusted or used.
    Runtime(String),
    /// A step failed; the daemons made so far were stopped and the directory removal
    /// was tried.
    Failed {
        /// The step that failed.
        step: StartStep,
        /// Why, without secrets.
        cause: String,
        /// The run's directory, when it could not be removed.
        left: Option<PathBuf>,
    },
    /// A stop signal arrived; the daemons made so far were stopped and the directory
    /// removal was tried.
    Interrupted {
        /// The step the run was in.
        step: StartStep,
        /// The run's directory, when it could not be removed.
        left: Option<PathBuf>,
    },
}

impl RunRefusal {
    /// The operator-facing reason.
    #[must_use]
    pub fn statement(&self) -> String {
        match self {
            Self::Unsupported => "rustain try runs only on Linux, in a build with the relay \
                server and the peer transport (the relay-server and p2p features). Nothing was \
                started."
                .to_owned(),
            Self::Host(reason) => {
                format!("this host cannot run rustain try: {reason}. Nothing was started.")
            }
            Self::Privileged => "rustain try runs as an ordinary user and refuses to run as \
                root. Nothing was started."
                .to_owned(),
            Self::Spec(reason) => format!("the run is not valid: {reason}. Nothing was started."),
            Self::Runtime(reason) => {
                format!(
                    "there is no usable runtime directory: {reason}. Set XDG_RUNTIME_DIR to a \
                     directory you own on a local disk (a login session normally does). Nothing \
                     was started."
                )
            }
            Self::Failed { step, cause, left } => format!(
                "the run stopped while {}: {cause}. {}",
                step.describe(),
                cleanup_sentence(left.as_deref())
            ),
            Self::Interrupted { step, left } => format!(
                "the run was interrupted while {}. {}",
                step.describe(),
                cleanup_sentence(left.as_deref())
            ),
        }
    }

    /// The same refusal, with what teardown found: the directory it could not remove.
    #[must_use]
    pub fn leaving(self, left: Option<PathBuf>) -> Self {
        match self {
            Self::Failed { step, cause, .. } => Self::Failed { step, cause, left },
            Self::Interrupted { step, .. } => Self::Interrupted { step, left },
            other => other,
        }
    }
}

/// The one sentence about what is left, said once, after teardown.
fn cleanup_sentence(left: Option<&std::path::Path>) -> String {
    match left {
        None => "Everything this run made was stopped and removed.".to_owned(),
        Some(dir) => format!(
            "Its daemons were stopped, but its directory could not be removed and is still at {}.",
            dir.display()
        ),
    }
}

impl std::fmt::Display for RunRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.statement())
    }
}

impl std::error::Error for RunRefusal {}

/// A build or platform without the run: the type exists so every build names it, and
/// the only thing it does is refuse, before any directory is made.
#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
pub enum OwnedRun {}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
impl OwnedRun {
    /// Always [`RunRefusal::Unsupported`].
    ///
    /// # Errors
    /// Always.
    pub async fn start(spec: RunSpec) -> Result<Self, RunRefusal> {
        drop(spec);
        Err(RunRefusal::Unsupported)
    }
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub use live::{ActorHome, OwnedRun, RunActor, Stop, StopSignal};

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod live {
    use std::ffi::{CString, OsString};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{
        DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
        PermissionsExt as _,
    };
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use tokio::signal::unix::{Signal, SignalKind, signal};

    use super::{
        ProviderEnv, RefusalSink, RunRefusal, RunSpec, SeedFile, StartStep, provider_environment,
    };
    use crate::adapters::cli::relay::pair_local::{self, LocalArgs, LocalOptions, LocalRun};
    use crate::adapters::relay_admission::{RefusalReporter, safe};
    use crate::adapters::try_pack::child::{
        ChildState, Keep, child_state, close_range_supported, on_main_thread, open_ca, prepare,
        signal_group,
    };
    use crate::domain::services::pairing::{Hex, PublicKey};

    /// Every run directory starts with this, then twelve hexadecimal characters.
    const RUN_PREFIX: &str = "rustain-try-";
    const ID_HEX: usize = 12;
    /// A Unix socket path holds 107 bytes and a terminator.
    const SOCKET_PATH_MAX: usize = 107;
    /// The environment names a child inherits from its launcher; nothing else is passed.
    const PASSED: [&str; 3] = ["PATH", "TERM", "LANG"];

    fn euid() -> u32 {
        // SAFETY: `geteuid` has no preconditions.
        unsafe { libc::geteuid() }
    }

    fn failed(step: StartStep, cause: impl std::fmt::Display) -> RunRefusal {
        RunRefusal::Failed {
            step,
            cause: cause.to_string(),
            left: None,
        }
    }

    // ─── the host and the preflight ─────────────────────────────────────────

    /// What the preflight reads from the host.
    struct Host {
        euid: u32,
        runtime_dir: Option<PathBuf>,
        temp_dirs: Vec<PathBuf>,
        /// The kernel has `close_range` with its close-on-exec flag.
        close_range: bool,
    }

    impl Host {
        fn detect() -> Self {
            let named = |name: &str| {
                std::env::var_os(name)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            };
            let mut temp_dirs = vec![PathBuf::from("/tmp"), PathBuf::from("/dev/shm")];
            temp_dirs.extend(named("TMPDIR"));
            Self {
                euid: euid(),
                runtime_dir: named("XDG_RUNTIME_DIR"),
                temp_dirs,
                close_range: close_range_supported(),
            }
        }
    }

    fn valid_name(name: &str) -> bool {
        let mut chars = name.chars();
        name.len() <= 8
            && chars.next().is_some_and(|first| first.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    }

    fn check_spec(spec: &RunSpec) -> Result<(), RunRefusal> {
        let invalid = |reason: &str| Err(RunRefusal::Spec(reason.to_owned()));
        if spec.actors.is_empty() {
            return invalid("a run needs at least one actor");
        }
        if spec.actors.iter().any(|name| !valid_name(name)) {
            return invalid(
                "an actor name is one to eight lowercase letters or digits, starting with a letter",
            );
        }
        let mut seen: Vec<&String> = Vec::new();
        for name in &spec.actors {
            if seen.contains(&name) {
                return invalid("an actor name is used twice");
            }
            seen.push(name);
        }
        if !spec.actors.contains(&spec.issuer) {
            return invalid("the issuer is not one of the actors");
        }
        let executable = std::fs::metadata(&spec.binary)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
        if !spec.binary.is_absolute() || !executable {
            return invalid("the executable must be an absolute path to an executable file");
        }
        if spec.ready_timeout.is_zero() || spec.stop_timeout.is_zero() {
            return invalid("the bounds must not be zero");
        }
        for file in &spec.seed {
            let plain = file
                .path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
            if !spec.actors.contains(&file.actor) || file.path.as_os_str().is_empty() || !plain {
                return invalid(
                    "a seed file names an actor of the run and a plain path under its workspace",
                );
            }
        }
        Ok(())
    }

    /// The longest Unix socket path an actor's daemon will bind under `root`.
    fn longest_socket(root: &Path, name_len: usize) -> usize {
        root.as_os_str().len()
            + 1
            + RUN_PREFIX.len()
            + ID_HEX
            + "/a/".len()
            + name_len
            + "/d/daemons/".len()
            + 16
            + ".sock".len()
    }

    /// Everything that can be refused is refused here, and nothing is made. The result
    /// is the runtime directory the run will be made in.
    fn preflight(spec: &RunSpec, host: &Host) -> Result<PathBuf, RunRefusal> {
        if host.euid == 0 {
            return Err(RunRefusal::Privileged);
        }
        if !host.close_range {
            return Err(RunRefusal::Host(
                "the kernel is older than Linux 5.11 and has no close_range with its \
                 close-on-exec flag, which is how each child is kept from inheriting the \
                 launcher's descriptors"
                    .to_owned(),
            ));
        }
        check_spec(spec)?;
        let root = spec
            .runtime_root
            .clone()
            .or_else(|| host.runtime_dir.clone())
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", host.euid)));
        let runtime = |reason: &str| RunRefusal::Runtime(format!("{} {reason}", root.display()));
        if !root.is_absolute() {
            return Err(runtime("is not an absolute path"));
        }
        if host.temp_dirs.iter().any(|temp| root.starts_with(temp)) {
            return Err(runtime(
                "is inside a temporary directory, where a tool of the run could write the \
                 run's configuration",
            ));
        }
        let longest = spec.actors.iter().map(String::len).max().unwrap_or(0);
        if longest_socket(&root, longest) > SOCKET_PATH_MAX {
            return Err(runtime(
                "is too long: the daemons' sockets would not fit a Unix socket path",
            ));
        }
        // The same descriptor walk the relay applies to its admission root: no link on the
        // way, every directory this account's or root's and writable by no one else, no
        // ACL, a local file system.
        if safe::open_root(&root).is_err() {
            return Err(runtime(
                "is not a directory this account can trust (it is missing or unreadable, \
                 behind a link, another account's, writable by others, or not on a local \
                 file system)",
            ));
        }
        let ours = std::fs::metadata(&root).is_ok_and(|meta| meta.uid() == host.euid);
        let path = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| runtime("contains a NUL byte"))?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        let usable = unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } == 0;
        if !ours || !usable {
            return Err(runtime(
                "is not a directory this account owns and can write",
            ));
        }
        Ok(root)
    }

    // ─── directories ────────────────────────────────────────────────────────

    fn private_dir(path: &Path) -> std::io::Result<()> {
        std::fs::DirBuilder::new().mode(0o700).create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }

    /// The one directory object a run creates, removed by device and inode.
    struct OwnedDir {
        path: PathBuf,
        identity: (u64, u64),
    }

    impl OwnedDir {
        fn create(path: &Path) -> std::io::Result<Self> {
            private_dir(path)?;
            match std::fs::symlink_metadata(path) {
                Ok(meta) => Ok(Self {
                    path: path.to_path_buf(),
                    identity: (meta.dev(), meta.ino()),
                }),
                Err(error) => {
                    let _ = std::fs::remove_dir(path);
                    Err(error)
                }
            }
        }
    }

    impl OwnedDir {
        fn present(&self) -> bool {
            std::fs::symlink_metadata(&self.path)
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        }

        /// Remove the directory this run made, if it is still that object. The path
        /// when it is still there afterwards.
        fn remove(self) -> Option<PathBuf> {
            if self.present() {
                let _ = std::fs::remove_dir_all(&self.path);
            }
            self.present().then(|| self.path.clone())
        }
    }

    impl Drop for OwnedDir {
        fn drop(&mut self) {
            if self.present() {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }

    // ─── an actor's home ────────────────────────────────────────────────────

    /// Where one actor lives: every directory its daemon reads or writes, all inside
    /// the run's directory and all `0700`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ActorHome {
        /// The actor's name.
        pub name: String,
        /// The actor's own directory.
        pub root: PathBuf,
        /// `HOME`; the XDG directories sit under it.
        pub home: PathBuf,
        /// `RUSTAIN_DATA_DIR`.
        pub data_dir: PathBuf,
        /// `RUSTAIN_CONFIG_DIR`; holds an empty `config.toml`.
        pub config_dir: PathBuf,
        /// The directory the daemon runs in.
        pub workspace: PathBuf,
        /// `TMPDIR`.
        pub tmp_dir: PathBuf,
        /// `XDG_RUNTIME_DIR`.
        pub runtime_dir: PathBuf,
    }

    impl ActorHome {
        fn create(actors_dir: &Path, name: &str) -> std::io::Result<Self> {
            let root = actors_dir.join(name);
            let home = root.join("h");
            let made = Self {
                name: name.to_owned(),
                data_dir: root.join("d"),
                config_dir: root.join("c"),
                workspace: root.join("w"),
                tmp_dir: root.join("t"),
                runtime_dir: root.join("x"),
                home,
                root,
            };
            private_dir(&made.root)?;
            for dir in [
                made.home.clone(),
                made.home.join(".config"),
                made.home.join(".local"),
                made.home.join(".local").join("share"),
                made.home.join(".local").join("state"),
                made.home.join(".cache"),
                made.data_dir.clone(),
                made.config_dir.clone(),
                made.workspace.clone(),
                made.tmp_dir.clone(),
                made.runtime_dir.clone(),
            ] {
                private_dir(&dir)?;
            }
            // A named config directory must hold a `config.toml`; this one is empty, so
            // the actor has no provider, profile or key of its own.
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(made.config_dir.join("config.toml"))?;
            Ok(made)
        }

        /// The environment of this actor's processes: its own directories, plus `PATH`,
        /// `TERM` and `LANG` from the launcher. Nothing else is inherited, so no vendor
        /// key, proxy, token or `RUSTAIN_*` setting of the launcher reaches an actor.
        #[must_use]
        pub fn environment(&self) -> Vec<(&'static str, OsString)> {
            self.environment_from(|name| std::env::var_os(name))
        }

        fn environment_from(
            &self,
            parent: impl Fn(&str) -> Option<OsString>,
        ) -> Vec<(&'static str, OsString)> {
            let mut env: Vec<(&'static str, OsString)> = vec![
                ("HOME", self.home.clone().into_os_string()),
                (
                    "XDG_CONFIG_HOME",
                    self.home.join(".config").into_os_string(),
                ),
                (
                    "XDG_DATA_HOME",
                    self.home.join(".local").join("share").into_os_string(),
                ),
                (
                    "XDG_STATE_HOME",
                    self.home.join(".local").join("state").into_os_string(),
                ),
                ("XDG_CACHE_HOME", self.home.join(".cache").into_os_string()),
                ("XDG_RUNTIME_DIR", self.runtime_dir.clone().into_os_string()),
                ("TMPDIR", self.tmp_dir.clone().into_os_string()),
                ("RUSTAIN_DATA_DIR", self.data_dir.clone().into_os_string()),
                (
                    "RUSTAIN_CONFIG_DIR",
                    self.config_dir.clone().into_os_string(),
                ),
            ];
            for name in PASSED {
                if let Some(value) = parent(name).filter(|value| !value.is_empty()) {
                    env.push((name, value));
                }
            }
            env
        }
    }

    // ─── an owned child ─────────────────────────────────────────────────────

    /// One actor of a run: its home and its daemon, which this run started and owns.
    pub struct RunActor {
        home: ActorHome,
        child: Child,
        /// Set once the child was reaped, with how it ended.
        exit: Option<String>,
        /// This run stopped the daemon on purpose ([`OwnedRun::stop_actor`]): its ending is
        /// not a reason for the run to stop.
        retired: bool,
    }

    impl RunActor {
        /// The actor's name.
        #[must_use]
        pub fn name(&self) -> &str {
            &self.home.name
        }

        /// The actor's directories.
        #[must_use]
        pub fn home(&self) -> &ActorHome {
            &self.home
        }

        /// The process id of the actor's daemon.
        #[must_use]
        pub fn pid(&self) -> u32 {
            self.child.id()
        }

        /// Whether the daemon wrote its own record, inside its own home, and bound its
        /// own socket there.
        fn ready(&self) -> bool {
            let record =
                crate::infrastructure::paths::daemon_pid_path_uncreated(&self.home.workspace);
            let Ok(text) = std::fs::read_to_string(record) else {
                return false;
            };
            let Ok(table) = text.parse::<toml::Table>() else {
                return false;
            };
            let ours = table.get("pid").and_then(toml::Value::as_integer)
                == Some(i64::from(self.child.id()));
            let socket = table
                .get("socket_path")
                .and_then(toml::Value::as_str)
                .map(PathBuf::from);
            ours && socket.is_some_and(|socket| {
                socket.starts_with(&self.home.data_dir)
                    && std::fs::symlink_metadata(&socket)
                        .is_ok_and(|meta| meta.file_type().is_socket())
            })
        }

        /// How the daemon ended, if it has: reaps it, after ending every process left
        /// in its group (the group id is only used while the leader is not yet reaped,
        /// so it cannot belong to anyone else).
        fn reap(&mut self) -> Option<String> {
            if self.exit.is_none() && child_state(self.child.id()) != ChildState::Running {
                self.finish();
            }
            self.exit.clone()
        }

        /// Stop this daemon on purpose, and only if it is still the one this run started and
        /// still running: one that ended before this call ended on its own (a crash), which is
        /// never passed off as the stop a script asked for.
        ///
        /// # Errors
        /// The daemon had already ended, and how.
        fn retire(&mut self) -> Result<(), String> {
            if let Some(status) = self.reap() {
                return Err(format!(
                    "the rustain of {} ended on its own ({status}) before it was stopped",
                    self.name()
                ));
            }
            self.finish();
            self.retired = true;
            Ok(())
        }

        /// Kill the group and reap the leader. A child that is gone (reaped behind this
        /// run's back, as when `SIGCHLD` is ignored) is never signalled: its number may
        /// belong to someone else by now.
        fn finish(&mut self) {
            if self.exit.is_some() {
                return;
            }
            if child_state(self.child.id()) == ChildState::Gone {
                self.exit = Some("it was gone before this run read its status".to_owned());
                return;
            }
            signal_group(self.child.id(), libc::SIGKILL);
            self.exit = Some(match self.child.wait() {
                Ok(status) => status.to_string(),
                Err(error) => format!("status unknown: {error}"),
            });
        }
    }

    /// Start one actor's daemon: its own process group, its own environment, the run's
    /// public CA on a read-only descriptor of its own, output in a private file.
    ///
    /// `PR_SET_PDEATHSIG` fires when the *thread* that forked exits, so this refuses
    /// unless it runs on the process's main thread, the one thread that cannot retire.
    /// A caller awaits [`OwnedRun::start`] on the main thread (the future given to
    /// `block_on` in `main`), not in `tokio::spawn` or `spawn_blocking`.
    fn spawn_daemon(
        binary: &Path,
        join_dir: &Path,
        ca_path: &Path,
        home: ActorHome,
        provider: Option<&ProviderEnv>,
    ) -> std::io::Result<RunActor> {
        if !on_main_thread() {
            return Err(std::io::Error::other(
                "a run must be started on the main thread: a daemon dies with the thread \
                 that started it",
            ));
        }
        let log = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.root.join("daemon.log"))?;
        let ca = open_ca(ca_path)?;
        let ca_fd = ca.as_raw_fd();
        let launcher = libc::pid_t::try_from(std::process::id())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        let mut command = Command::new(binary);
        command
            .env_clear()
            .envs(home.environment())
            .envs(provider_environment(provider))
            .current_dir(&home.workspace)
            .arg("--pair-local-run")
            .arg(join_dir)
            .arg("--pair-local-ca-fd")
            .arg(ca_fd.to_string())
            .args(["daemon", "start", "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .process_group(0);
        let keep = Keep::new(&[ca_fd])?;
        // SAFETY: the closure calls only `prepare`, which is async-signal-safe and
        // allocation-free; `ca_fd` stays open until after the spawn.
        unsafe {
            command.pre_exec(move || prepare(launcher, keep, false));
        }
        let child = command.spawn()?;
        drop(ca);
        Ok(RunActor {
            home,
            child,
            exit: None,
            retired: false,
        })
    }

    /// Wait until every daemon is ready, one has stopped, or the bound passes.
    async fn wait_ready(
        actors: &mut [RunActor],
        bound: Duration,
    ) -> Result<(), (StartStep, String)> {
        let deadline = Instant::now() + bound;
        loop {
            let mut waiting = None;
            for actor in actors.iter_mut() {
                if let Some(status) = actor.reap() {
                    return Err((
                        StartStep::Ready(actor.name().to_owned()),
                        format!("its daemon stopped before it was ready ({status})"),
                    ));
                }
                if waiting.is_none() && !actor.ready() {
                    waiting = Some(actor.name().to_owned());
                }
            }
            let Some(name) = waiting else {
                return Ok(());
            };
            if Instant::now() >= deadline {
                return Err((
                    StartStep::Ready(name),
                    format!(
                        "its daemon was not ready within {} seconds",
                        bound.as_secs()
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // ─── signals ────────────────────────────────────────────────────────────

    /// A signal that asks the run to stop.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StopSignal {
        /// SIGINT.
        Interrupt,
        /// SIGTERM.
        Terminate,
        /// SIGHUP: the terminal went away.
        Hangup,
        /// SIGQUIT.
        Quit,
    }

    struct Signals {
        interrupt: Signal,
        terminate: Signal,
        hangup: Signal,
        quit: Signal,
    }

    impl Signals {
        fn install() -> std::io::Result<Self> {
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
                hangup: signal(SignalKind::hangup())?,
                quit: signal(SignalKind::quit())?,
            })
        }

        async fn next(&mut self) -> StopSignal {
            tokio::select! {
                _ = self.interrupt.recv() => StopSignal::Interrupt,
                _ = self.terminate.recv() => StopSignal::Terminate,
                _ = self.hangup.recv() => StopSignal::Hangup,
                _ = self.quit.recv() => StopSignal::Quit,
            }
        }
    }

    /// Run `work`, unless a stop signal arrives first: then the future is dropped (and
    /// with it whatever it was building) and the signal is reported with the step.
    async fn guarded<T>(
        signals: &mut Signals,
        step: StartStep,
        work: impl Future<Output = T>,
    ) -> Result<T, RunRefusal> {
        tokio::select! {
            out = work => Ok(out),
            _ = signals.next() => Err(RunRefusal::Interrupted { step, left: None }),
        }
    }

    /// Why a running run should stop.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Stop {
        /// SIGINT, SIGTERM, SIGHUP or SIGQUIT.
        Signal(StopSignal),
        /// An actor's daemon ended on its own.
        ActorExited {
            /// The actor.
            actor: String,
            /// How its daemon ended.
            status: String,
        },
    }

    // ─── the run ────────────────────────────────────────────────────────────

    /// What a run owns, in the order it is torn down. Dropping it is the teardown.
    struct Parts {
        actors: Vec<RunActor>,
        local: Option<LocalRun>,
        top: Option<OwnedDir>,
        stop_timeout: Duration,
    }

    impl Parts {
        fn stop_actors(&mut self) {
            // Politely, last started first.
            for actor in self.actors.iter().rev() {
                if actor.exit.is_none() && child_state(actor.pid()) == ChildState::Running {
                    signal_group(actor.pid(), libc::SIGTERM);
                }
            }
            let deadline = Instant::now() + self.stop_timeout;
            while Instant::now() < deadline
                && self.actors.iter().any(|actor| {
                    actor.exit.is_none() && child_state(actor.pid()) == ChildState::Running
                })
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            // Whatever is left, and every descendant that outlived its leader.
            for actor in &mut self.actors {
                actor.finish();
            }
        }
    }

    impl Parts {
        /// Stop what the run started, then the relay, then remove the directory. Says
        /// where the directory still is when it could not be removed.
        fn teardown(&mut self) -> Option<PathBuf> {
            self.stop_actors();
            drop(self.local.take());
            self.top.take().and_then(OwnedDir::remove)
        }
    }

    impl Drop for Parts {
        fn drop(&mut self) {
            let _ = self.teardown();
        }
    }

    /// What a started run knows about itself.
    struct Built {
        run_dir: PathBuf,
        join_dir: PathBuf,
        registrar_origin: String,
        relay_url: String,
        ca_path: PathBuf,
        roster_root: PathBuf,
        ids: Vec<(String, String)>,
    }

    /// A started run: a closed relay and an isolated rustain per actor, all ready.
    pub struct OwnedRun {
        parts: Parts,
        signals: Signals,
        run_dir: PathBuf,
        join_dir: PathBuf,
        registrar_origin: String,
        relay_url: String,
        ca_path: PathBuf,
        roster_root: PathBuf,
        binary: PathBuf,
        ready_timeout: Duration,
        provider: Vec<ProviderEnv>,
        ids: Vec<(String, String)>,
    }

    /// The relay's reporter, which hands each line to the caller's sink.
    fn reporter_of(sink: &RefusalSink) -> std::sync::Arc<RefusalReporter> {
        let sink = std::sync::Arc::clone(&sink.0);
        RefusalReporter::with_sink(Duration::from_secs(1), move |line| sink(line))
    }

    /// Write one file under an actor's configuration directory, replacing what the run
    /// itself put there (the empty `config.toml`) and nothing else.
    fn write_config(home: &ActorHome, path: &Path, contents: &str) -> std::io::Result<()> {
        use std::io::Write as _;
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
        let names = path
            .components()
            .map(|part| match part {
                std::path::Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?;
        let (last, directories) = names.split_last().ok_or_else(invalid)?;
        let mut target = home.config_dir.clone();
        for directory in directories {
            target.push(directory);
            match private_dir(&target) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(error);
                }
                _ => {}
            }
        }
        target.push(last);
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&target)?
            .write_all(contents.as_bytes())
    }

    /// Put one seed file into an actor's workspace, before its daemon exists.
    fn write_seed(home: &ActorHome, file: &SeedFile) -> std::io::Result<()> {
        use std::io::Write as _;
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
        let names = file
            .path
            .components()
            .map(|part| match part {
                std::path::Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?;
        let (last, directories) = names.split_last().ok_or_else(invalid)?;
        let mut path = home.workspace.clone();
        for directory in directories {
            path.push(directory);
            match private_dir(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(error);
                }
                _ => {}
            }
        }
        path.push(last);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?
            .write_all(file.contents.as_bytes())
    }

    /// A relay refusal as a cause: its own closing "Nothing was started." is dropped,
    /// because the run says what it left, once.
    fn relay_cause(refusal: &pair_local::LocalRefusal) -> String {
        let text = refusal.statement();
        let text = text.strip_suffix(" Nothing was started.").unwrap_or(&text);
        text.trim_end_matches('.').to_owned()
    }

    /// The public identity of the actor the run lets mint.
    fn issuer_id(data_dir: &Path) -> Result<PublicKey, String> {
        endpoint_bytes(data_dir).map(Hex)
    }

    /// The endpoint public key of the identity under `data_dir`, made if there is none.
    fn endpoint_bytes(data_dir: &Path) -> Result<[u8; 32], String> {
        let signer = crate::adapters::rap::IdentityKeyStore::new(data_dir)
            .load_or_generate()
            .map_err(|error| error.to_string())?;
        let key = ed25519_dalek::SigningKey::from_bytes(&signer.transport_secret_key_bytes());
        Ok(key.verifying_key().to_bytes())
    }

    impl OwnedRun {
        /// Start a run: preflight, then the directory, the actors' homes, the closed
        /// relay and every daemon, ready.
        ///
        /// # Errors
        /// A refusal before anything is made ([`RunRefusal::Unsupported`],
        /// [`RunRefusal::Privileged`], [`RunRefusal::Spec`], [`RunRefusal::Runtime`]), or
        /// a failed or interrupted step, after which everything made was stopped and
        /// removed.
        pub async fn start(spec: RunSpec) -> Result<Self, RunRefusal> {
            Self::start_on(spec, Host::detect()).await
        }

        async fn start_on(spec: RunSpec, host: Host) -> Result<Self, RunRefusal> {
            let root = preflight(&spec, &host)?;
            let mut signals =
                Signals::install().map_err(|error| failed(StartStep::Preflight, error))?;
            let mut parts = Parts {
                actors: Vec::new(),
                local: None,
                top: None,
                stop_timeout: spec.stop_timeout,
            };
            let built = Self::build(&spec, &root, &mut parts, &mut signals).await;
            match built {
                Ok(built) => Ok(Self {
                    parts,
                    signals,
                    run_dir: built.run_dir,
                    join_dir: built.join_dir,
                    registrar_origin: built.registrar_origin,
                    relay_url: built.relay_url,
                    ca_path: built.ca_path,
                    roster_root: built.roster_root,
                    binary: spec.binary.clone(),
                    ready_timeout: spec.ready_timeout,
                    provider: spec.provider.clone(),
                    ids: built.ids,
                }),
                // Teardown first, so the statement can say what it left.
                Err(refusal) => Err(refusal.leaving(parts.teardown())),
            }
        }

        /// Every step after the preflight, filling `parts` as it goes: whatever it holds
        /// when this returns an error is torn down by the caller.
        async fn build(
            spec: &RunSpec,
            root: &Path,
            parts: &mut Parts,
            signals: &mut Signals,
        ) -> Result<Built, RunRefusal> {
            let mut id = [0_u8; ID_HEX / 2];
            rand_core::RngCore::try_fill_bytes(&mut rand_core::OsRng, &mut id)
                .map_err(|error| failed(StartStep::Directory, error))?;
            let run_dir = root.join(format!("{RUN_PREFIX}{}", hex::encode(id)));
            parts.top = Some(
                OwnedDir::create(&run_dir).map_err(|error| failed(StartStep::Directory, error))?,
            );

            let actors_dir = run_dir.join("a");
            private_dir(&actors_dir).map_err(|error| failed(StartStep::Directory, error))?;
            let mut homes = Vec::with_capacity(spec.actors.len());
            for name in &spec.actors {
                let home = ActorHome::create(&actors_dir, name)
                    .map_err(|error| failed(StartStep::Home(name.clone()), error))?;
                homes.push(home);
            }
            for file in &spec.seed {
                if let Some(home) = homes.iter().find(|home| home.name == file.actor) {
                    write_seed(home, file)
                        .map_err(|error| failed(StartStep::Home(file.actor.clone()), error))?;
                }
            }
            // Every actor's identity exists before any daemon does, so a profile can name
            // the others by it.
            let mut ids = Vec::with_capacity(homes.len());
            for home in &homes {
                let key = endpoint_bytes(&home.data_dir)
                    .map_err(|cause| failed(StartStep::Identity(home.name.clone()), cause))?;
                ids.push((home.name.clone(), hex::encode(key)));
            }
            if let Some(seed) = &spec.config {
                for home in &homes {
                    for (path, contents) in (seed.0)(&home.name, &ids) {
                        write_config(home, &path, &contents)
                            .map_err(|error| failed(StartStep::Home(home.name.clone()), error))?;
                    }
                }
            }
            let issuer_home = homes
                .iter()
                .find(|home| home.name == spec.issuer)
                .ok_or_else(|| {
                    RunRefusal::Spec("the issuer is not one of the actors".to_owned())
                })?;
            let issuer = issuer_id(&issuer_home.data_dir)
                .map_err(|cause| failed(StartStep::Identity(spec.issuer.clone()), cause))?;

            let join_dir = run_dir.join("relay");
            let args = LocalArgs {
                run_dir: join_dir.clone(),
                issuer,
            };
            let options = LocalOptions {
                reporter: spec.refusals.as_ref().map(reporter_of),
            };
            let local = guarded(
                signals,
                StartStep::Relay,
                pair_local::start_with(&args, &options),
            )
            .await?
            .map_err(|refusal| failed(StartStep::Relay, relay_cause(&refusal)))?;
            let registrar_origin = local.registrar_origin.clone();
            let relay_url = local.relay_url.clone();
            let ca_path = local.ca_path.clone();
            let roster_root = local.roster_root.clone();
            parts.local = Some(local);

            for home in homes {
                let name = home.name.clone();
                let provider = spec.provider.iter().find(|entry| entry.actor == name);
                let actor = spawn_daemon(&spec.binary, &join_dir, &ca_path, home, provider)
                    .map_err(|error| failed(StartStep::Start(name), error))?;
                parts.actors.push(actor);
            }
            guarded(
                signals,
                StartStep::Daemons,
                wait_ready(&mut parts.actors, spec.ready_timeout),
            )
            .await?
            .map_err(|(step, cause)| RunRefusal::Failed {
                step,
                cause,
                left: None,
            })?;

            Ok(Built {
                run_dir,
                join_dir,
                registrar_origin,
                relay_url,
                ca_path,
                roster_root,
                ids,
            })
        }

        /// The endpoint public key of `actor`, in hex: the identity its daemon will use.
        #[must_use]
        pub fn endpoint_id(&self, actor: &str) -> Option<&str> {
            self.ids
                .iter()
                .find(|(name, _)| name == actor)
                .map(|(_, id)| id.as_str())
        }

        /// Start one more actor after the run is up (an actor that joins late, such as a
        /// stranger or a fourth room member): its own home, `seed` into its workspace,
        /// `config` (paths under its own configuration directory) before its daemon starts,
        /// its own daemon joined to the run, and ready. Nothing else of the run changes.
        ///
        /// # Errors
        /// The name is not valid or is taken, or a step failed; what this call made is
        /// stopped, and the run goes on without it.
        pub async fn add_actor(
            &mut self,
            name: &str,
            seed: &[SeedFile],
            config: &[(PathBuf, String)],
        ) -> Result<(), RunRefusal> {
            let invalid = |reason: &str| Err(RunRefusal::Spec(reason.to_owned()));
            if !valid_name(name) {
                return invalid("an actor name is one to eight lowercase letters or digits");
            }
            if self.actor(name).is_some() {
                return invalid("an actor name is used twice");
            }
            let plain = |file: &SeedFile| {
                file.actor == name
                    && file
                        .path
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_)))
            };
            if !seed.iter().all(plain) {
                return invalid("a seed file names this actor and a plain path");
            }
            let home = ActorHome::create(&self.run_dir.join("a"), name)
                .map_err(|error| failed(StartStep::Home(name.to_owned()), error))?;
            for file in seed {
                write_seed(&home, file)
                    .map_err(|error| failed(StartStep::Home(name.to_owned()), error))?;
            }
            for (path, contents) in config {
                write_config(&home, path, contents)
                    .map_err(|error| failed(StartStep::Home(name.to_owned()), error))?;
            }
            let key = endpoint_bytes(&home.data_dir)
                .map_err(|cause| failed(StartStep::Identity(name.to_owned()), cause))?;
            let provider = self.provider.iter().find(|entry| entry.actor == name);
            let actor = spawn_daemon(&self.binary, &self.join_dir, &self.ca_path, home, provider)
                .map_err(|error| failed(StartStep::Start(name.to_owned()), error))?;
            let first = self.parts.actors.len();
            self.parts.actors.push(actor);
            let waited = wait_ready(&mut self.parts.actors[first..], self.ready_timeout).await;
            if let Err((step, cause)) = waited {
                if let Some(mut late) = self.parts.actors.pop() {
                    late.finish();
                }
                return Err(RunRefusal::Failed {
                    step,
                    cause,
                    left: None,
                });
            }
            self.ids.push((name.to_owned(), hex::encode(key)));
            Ok(())
        }

        /// The run's own directory: everything the run made is inside it.
        #[must_use]
        pub fn run_dir(&self) -> &Path {
            &self.run_dir
        }

        /// The directory a participant names with `--pair-local-run`.
        #[must_use]
        pub fn join_dir(&self) -> &Path {
            &self.join_dir
        }

        /// The registrar origin: `https://127.0.0.1:<port>`.
        #[must_use]
        pub fn registrar_origin(&self) -> &str {
            &self.registrar_origin
        }

        /// The relay URL: `https://127.0.0.1:<port>/`.
        #[must_use]
        pub fn relay_url(&self) -> &str {
            &self.relay_url
        }

        /// The run's public CA certificate.
        #[must_use]
        pub fn ca_path(&self) -> &Path {
            &self.ca_path
        }

        /// The relay's admission root: its roster is the run's only grant.
        #[must_use]
        pub fn roster_root(&self) -> &Path {
            &self.roster_root
        }

        /// The actors, in the order they were named.
        #[must_use]
        pub fn actors(&self) -> &[RunActor] {
            &self.parts.actors
        }

        /// The actor called `name`.
        #[must_use]
        pub fn actor(&self, name: &str) -> Option<&RunActor> {
            self.parts.actors.iter().find(|actor| actor.name() == name)
        }

        /// Wait until the run should stop: SIGINT, SIGTERM or an actor's daemon ending
        /// on its own. Nothing is stopped here; drop or [`Self::shutdown`] the run.
        pub async fn wait_for_stop(&mut self) -> Stop {
            loop {
                for actor in &mut self.parts.actors {
                    if actor.retired {
                        continue;
                    }
                    if let Some(status) = actor.reap() {
                        return Stop::ActorExited {
                            actor: actor.name().to_owned(),
                            status,
                        };
                    }
                }
                tokio::select! {
                    signal = self.signals.next() => return Stop::Signal(signal),
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }

        /// End one actor's daemon now, as a person closing their machine does: its process
        /// group is killed and reaped, the run goes on without it, and its ending is no reason
        /// for the run to stop. The actor stays in the run (its home, its identity).
        ///
        /// # Errors
        /// The actor is not part of this run.
        pub fn stop_actor(&mut self, name: &str) -> Result<(), RunRefusal> {
            let actor = self
                .parts
                .actors
                .iter_mut()
                .find(|actor| actor.name() == name)
                .ok_or_else(|| {
                    RunRefusal::Spec("the actor to stop is not part of this run".to_owned())
                })?;
            actor.retire().map_err(RunRefusal::Spec)
        }

        /// Cut the closed relay: its listeners close and every session through it ends.
        /// The actors keep running, and nothing else of the run changes. A relay that is
        /// already cut stays cut.
        ///
        /// # Errors
        /// The relay did not stop cleanly; it is not serving either way.
        pub async fn cut_relay(&mut self) -> Result<(), pair_local::LocalRefusal> {
            match self.parts.local.as_mut() {
                Some(local) => local.cut_relay().await,
                None => Ok(()),
            }
        }

        /// Bring the relay back: the same certificate, admission and ports. It never
        /// starts on other ports; if one is lost the relay stays cut and this says so.
        ///
        /// # Errors
        /// The relay could not come back on the ports it had.
        pub async fn restore_relay(&mut self) -> Result<(), pair_local::LocalRefusal> {
            match self.parts.local.as_mut() {
                Some(local) => local.restore_relay().await,
                None => Ok(()),
            }
        }

        /// Stop the run now: the same teardown as a drop, bounded by
        /// [`RunSpec::stop_timeout`], blocking the calling thread while it lasts.
        pub fn shutdown(self) {
            drop(self);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn root() -> tempfile::TempDir {
            tempfile::tempdir().expect("dir")
        }

        fn spec(root: &Path) -> RunSpec {
            let mut spec =
                RunSpec::new(std::env::current_exe().expect("exe"), &["hq", "srv"], "srv");
            spec.runtime_root = Some(root.to_path_buf());
            spec
        }

        fn host(euid: u32) -> Host {
            Host {
                euid,
                runtime_dir: None,
                temp_dirs: Vec::new(),
                close_range: true,
            }
        }

        fn empty(root: &tempfile::TempDir) -> bool {
            std::fs::read_dir(root.path())
                .expect("list")
                .next()
                .is_none()
        }

        fn refusal(spec: RunSpec, host: Host) -> RunRefusal {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime
                .block_on(OwnedRun::start_on(spec, host))
                .err()
                .expect("refused")
        }

        #[test]
        fn a_daemon_is_not_started_off_the_main_thread() {
            let root = root();
            let actors = root.path().join("a");
            private_dir(&actors).expect("dir");
            let home = ActorHome::create(&actors, "hq").expect("home");
            let base = root.path().to_path_buf();
            let error = std::thread::spawn(move || {
                spawn_daemon(Path::new("/bin/true"), &base, &base, home, None).err()
            })
            .join()
            .expect("thread")
            .expect("refused");
            assert!(error.to_string().contains("main thread"), "{error}");
            assert!(
                !root.path().join("a/hq/daemon.log").exists(),
                "nothing was opened before the refusal"
            );
        }

        #[test]
        fn a_daemon_that_ended_by_itself_is_not_a_stop_and_a_running_one_is_stopped() {
            let root = root();
            let actors = root.path().join("a");
            private_dir(&actors).expect("dir");
            let actor = |name: &str, command: &str, args: &[&str]| RunActor {
                home: ActorHome::create(&actors, name).expect("home"),
                child: Command::new(command).args(args).spawn().expect("spawn"),
                exit: None,
                retired: false,
            };
            // It crashed (here: ended) before the script's stop: that is an error, never a
            // retirement, and the run's wait for a stop would still see it.
            let mut crashed = actor("crashed", "true", &[]);
            wait_for_exit(crashed.pid());
            let why = crashed.retire().expect_err("a crash is not a stop");
            assert!(why.contains("ended on its own"), "{why}");
            assert!(!crashed.retired);
            // A daemon still running is stopped, and its ending is then no reason to stop.
            let mut running = actor("running", "sleep", &["30"]);
            running.retire().expect("a running daemon is stopped");
            assert!(running.retired);
            assert!(running.exit.is_some());
            assert_eq!(child_state(running.pid()), ChildState::Gone);
        }

        #[test]
        fn a_child_is_running_then_exited_then_gone_and_gone_is_never_signalled() {
            let mut child = Command::new("sleep").arg("30").spawn().expect("sleep");
            let pid = child.id();
            assert_eq!(child_state(pid), ChildState::Running);
            child.kill().expect("kill");
            wait_for_exit(pid);
            assert_eq!(child_state(pid), ChildState::Exited);
            child.wait().expect("reap");
            assert_eq!(child_state(pid), ChildState::Gone);

            // An actor whose child was reaped behind the run's back is finished without
            // a signal and without waiting.
            let mut quick = Command::new("true").spawn().expect("true");
            let quick_pid = quick.id();
            wait_for_exit(quick_pid);
            let first = quick.wait().expect("reaped elsewhere");
            assert!(first.success());
            let root = root();
            let actors = root.path().join("a");
            private_dir(&actors).expect("dir");
            let mut actor = RunActor {
                home: ActorHome::create(&actors, "hq").expect("home"),
                child: quick,
                exit: None,
                retired: false,
            };
            actor.finish();
            assert!(
                actor
                    .exit
                    .as_deref()
                    .is_some_and(|how| how.contains("gone")),
                "{:?}",
                actor.exit
            );
        }

        fn wait_for_exit(pid: u32) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while child_state(pid) == ChildState::Running {
                assert!(Instant::now() < deadline, "the child did not exit");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn a_statement_says_once_whether_the_directory_is_gone() {
            let step = StartStep::Ready("srv".to_owned());
            let failed = RunRefusal::Failed {
                step: step.clone(),
                cause: "its daemon stopped".to_owned(),
                left: None,
            };
            let interrupted = RunRefusal::Interrupted { step, left: None };
            for refusal in [&failed, &interrupted] {
                let text = refusal.statement();
                assert!(text.contains("stopped and removed"), "{text}");
                assert_eq!(text.matches("removed").count(), 1, "{text}");
                let kept = refusal
                    .clone()
                    .leaving(Some(PathBuf::from("/run/user/1/rustain-try-ab")));
                let text = kept.statement();
                assert!(
                    text.contains(
                        "could not be removed and is still at /run/user/1/rustain-try-ab"
                    ),
                    "{text}"
                );
                assert!(!text.contains("stopped and removed"), "{text}");
                assert_eq!(text.matches("removed").count(), 1, "{text}");
            }
            // A relay refusal brings no closing sentence of its own.
            let cause = relay_cause(&pair_local::LocalRefusal::Io("boom".to_owned()));
            assert!(
                !cause.contains("Nothing was started") && cause.ends_with("boom"),
                "{cause}"
            );
        }

        #[test]
        fn root_is_refused_before_anything_is_made() {
            let root = root();
            assert_eq!(refusal(spec(root.path()), host(0)), RunRefusal::Privileged);
            assert!(empty(&root));
        }

        #[test]
        fn a_kernel_without_close_range_is_refused_with_a_sentence_before_anything_is_made() {
            let root = root();
            let old = Host {
                close_range: false,
                ..host(1000)
            };
            let refused = refusal(spec(root.path()), old);
            assert!(matches!(refused, RunRefusal::Host(_)), "{refused:?}");
            let sentence = refused.statement();
            assert!(
                sentence.contains("5.11") && sentence.ends_with("Nothing was started."),
                "{sentence}"
            );
            assert!(empty(&root));
        }

        #[test]
        fn a_bad_spec_is_refused_before_anything_is_made() {
            let root = root();
            let bad = |edit: &dyn Fn(&mut RunSpec)| {
                let mut spec = spec(root.path());
                edit(&mut spec);
                assert!(
                    matches!(refusal(spec, host(1000)), RunRefusal::Spec(_)),
                    "a spec edit was accepted"
                );
            };
            bad(&|spec| spec.actors.clear());
            bad(&|spec| spec.actors.push("hq".to_owned()));
            bad(&|spec| spec.actors.push("Bad".to_owned()));
            bad(&|spec| spec.actors.push("toolongname".to_owned()));
            bad(&|spec| spec.issuer = "other".to_owned());
            bad(&|spec| spec.binary = PathBuf::from("relative/rustain"));
            bad(&|spec| spec.binary = root.path().join("missing"));
            bad(&|spec| spec.ready_timeout = Duration::ZERO);
            assert!(empty(&root));
        }

        #[test]
        fn a_runtime_directory_nobody_can_trust_is_refused_before_anything_is_made() {
            let base = root();
            let make = |name: &str, mode: u32| {
                let dir = base.path().join(name);
                std::fs::create_dir(&dir).expect("dir");
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode))
                    .expect("mode");
                dir
            };
            let runtime = |dir: &Path, host: Host| {
                let mut spec = spec(dir);
                spec.runtime_root = Some(dir.to_path_buf());
                match refusal(spec, host) {
                    RunRefusal::Runtime(reason) => reason,
                    other => panic!("not a runtime refusal: {other:?}"),
                }
            };
            let shared = make("shared", 0o770);
            assert!(runtime(&shared, host(1000)).contains("trust"));
            let sealed = make("sealed", 0o000);
            assert!(runtime(&sealed, host(1000)).contains("trust"));
            let fine = make("fine", 0o700);
            let in_temp = Host {
                close_range: true,
                euid: 1000,
                runtime_dir: None,
                temp_dirs: vec![base.path().to_path_buf()],
            };
            assert!(runtime(&fine, in_temp).contains("temporary"));
            assert!(runtime(Path::new("run/relative"), host(1000)).contains("absolute"));
            assert!(runtime(&base.path().join("missing"), host(1000)).contains("trust"));
            let mut long = fine.clone();
            for _ in 0..8 {
                long = long.join("a-directory-name-of-some-length");
            }
            assert!(runtime(&long, host(1000)).contains("too long"));
            for dir in [&shared, &sealed, &fine] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .expect("restore");
                assert!(
                    std::fs::read_dir(dir).expect("list").next().is_none(),
                    "{dir:?} was written to"
                );
            }
        }

        #[test]
        fn an_actor_gets_its_own_directories_and_an_allowlisted_environment() {
            let root = root();
            let dir = root.path().join("a");
            private_dir(&dir).expect("dir");
            let home = ActorHome::create(&dir, "hq").expect("home");
            for path in [
                &home.root,
                &home.home,
                &home.data_dir,
                &home.config_dir,
                &home.workspace,
                &home.tmp_dir,
                &home.runtime_dir,
            ] {
                assert!(path.starts_with(&home.root), "{path:?}");
                assert_eq!(
                    std::fs::metadata(path).expect("meta").mode() & 0o777,
                    0o700,
                    "{path:?}"
                );
            }
            assert!(home.config_dir.join("config.toml").is_file());
            let parent = |name: &str| -> Option<OsString> {
                match name {
                    "PATH" | "TERM" | "LANG" => Some(OsString::from(format!("parent-{name}"))),
                    "ANTHROPIC_API_KEY" | "HTTPS_PROXY" | "RUSTAIN_DATA_DIR" => {
                        Some(OsString::from("leaked"))
                    }
                    _ => None,
                }
            };
            let env = home.environment_from(parent);
            let names: Vec<&str> = env.iter().map(|(name, _)| *name).collect();
            assert_eq!(
                names,
                [
                    "HOME",
                    "XDG_CONFIG_HOME",
                    "XDG_DATA_HOME",
                    "XDG_STATE_HOME",
                    "XDG_CACHE_HOME",
                    "XDG_RUNTIME_DIR",
                    "TMPDIR",
                    "RUSTAIN_DATA_DIR",
                    "RUSTAIN_CONFIG_DIR",
                    "PATH",
                    "TERM",
                    "LANG",
                ]
            );
            for (name, value) in &env {
                if !PASSED.contains(name) {
                    assert!(Path::new(value).starts_with(&home.root), "{name}");
                }
            }
        }
    }
}
