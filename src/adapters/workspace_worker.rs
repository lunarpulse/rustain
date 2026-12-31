//! Linux enforced-workspace subprocess transport. Application permission
//! checks remain the caller's responsibility.
//!
//! Requests use bounded headers, paths and chunks. Files are limited to 64 MiB;
//! oversize input is rejected as `InvalidData`. A new prepare invalidates any
//! old ticket. Mutations are never replayed: lost responses are uncertain.
//!
//! Mutations resolve in the worker's Landlock domain, not in the host that
//! persists the session and checkpoint records.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use super::path_confinement::{ResolvedFile, WORKSPACE_FILE_LIMIT, WorkspaceAuthority};

const SENTINEL: &str = "--rustain-internal-workspace-worker-v1";
const MAX_PATH: usize = 4096;
const CHUNK: usize = 64 * 1024;
const READ: u8 = 1;
const PREPARE: u8 = 2;
const COMMIT: u8 = 3;
const DELETE: u8 = 4;
const ABORT: u8 = 5;

// One deadline covers a complete bootstrap or request, not each pipe operation.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);
const REAP_TIMEOUT: Duration = Duration::from_millis(100);

/// An opaque, single-use handle to one held target, valid only in its worker.
pub struct Ticket([u8; 16]);

/// `Transport` means the worker can no longer be used. For a submitted
/// mutation, `outcome_uncertain` means it may already have taken effect.
#[derive(Debug)]
pub enum WorkerError {
    Operation(io::Error),
    Transport {
        source: io::Error,
        outcome_uncertain: bool,
    },
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Operation(e) => write!(f, "workspace operation: {e}"),
            Self::Transport {
                source,
                outcome_uncertain,
            } => {
                write!(
                    f,
                    "workspace worker transport (outcome uncertain: {outcome_uncertain}): {source}"
                )
            }
        }
    }
}
impl std::error::Error for WorkerError {}

pub type SharedWorkspaceWorker = Arc<tokio::sync::Mutex<WorkspaceWorker>>;

/// One worker per enforced workspace, shared by tools and checkpoint storage.
/// The path is a stable display/key label; the descriptor, not the path, is
/// inherited at worker startup.
pub struct WorkspaceBinding {
    path: PathBuf,
    worker: SharedWorkspaceWorker,
    held_root: File,
    skill_reads: OnceLock<Arc<dyn crate::domain::ports::SecurityPort>>,
}

impl crate::domain::ports::WorkspaceAuthority for WorkspaceBinding {}

impl WorkspaceBinding {
    pub(crate) fn new(path: PathBuf, root: File) -> io::Result<Self> {
        let held_root = root.try_clone()?;
        Ok(Self {
            path,
            worker: Arc::new(tokio::sync::Mutex::new(WorkspaceWorker::from_root(root))),
            held_root,
            skill_reads: OnceLock::new(),
        })
    }

    /// The binding `manager` enforces its workspace with. `None`: the workspace is not
    /// enforced. A sandbox that returns another kind of authority is a bug and panics,
    /// because reading it as `None` would drop enforcement silently.
    pub(crate) fn of(manager: &dyn crate::domain::ports::SandboxManager) -> Option<&Self> {
        let authority: &dyn std::any::Any = manager.workspace_binding()?;
        match authority.downcast_ref::<Self>() {
            Some(binding) => Some(binding),
            None => {
                panic!("a sandbox returned a workspace authority that is not a WorkspaceBinding")
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn worker(&self) -> SharedWorkspaceWorker {
        Arc::clone(&self.worker)
    }

    pub(crate) fn checked_for_store(
        &self,
        address: &crate::infrastructure::session_store::SessionStoreAddress,
    ) -> anyhow::Result<CheckedWorkspaceWorker> {
        address.verify_held_workspace(&self.path, &self.held_root)?;
        Ok(CheckedWorkspaceWorker {
            worker: Arc::clone(&self.worker),
            root: self.path.clone(),
            sessions: address.sessions().to_path_buf(),
        })
    }

    pub(crate) fn bind_skill_reads(&self, security: Arc<dyn crate::domain::ports::SecurityPort>) {
        let _ = self.skill_reads.set(security);
    }

    pub(crate) fn skill_reads(&self) -> Option<Arc<dyn crate::domain::ports::SecurityPort>> {
        self.skill_reads.get().cloned()
    }

    /// Identity of the regular file at `relative` beneath the held workspace root (device
    /// and inode), resolved with `openat2` so no symlink, magic link or `..` can lead out of
    /// the root. An atomic same-content replacement yields a different token, which a byte
    /// digest cannot show (Story 23.12).
    #[cfg(feature = "lsp-diagnostics")]
    pub(crate) fn object_token(&self, relative: &Path) -> io::Result<String> {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::MetadataExt as _;
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
        const RESOLVE_NO_SYMLINKS: u64 = 0x04;
        const RESOLVE_BENEATH: u64 = 0x08;
        let path = std::ffi::CString::new(relative.as_os_str().as_bytes())
            .map_err(|_| invalid("path contains NUL"))?;
        let how = OpenHow {
            flags: (libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
            mode: 0,
            resolve: RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH,
        };
        // SAFETY: `path` is NUL-terminated, `how` is a valid `open_how` of the size passed,
        // and the root descriptor is owned by `self` for the whole call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.held_root.as_raw_fd(),
                path.as_ptr(),
                std::ptr::from_ref(&how),
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned by `openat2` and nothing else owns it.
        let file = unsafe { File::from_raw_fd(fd as i32) };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(invalid("not a regular file"));
        }
        Ok(format!("{}:{}", meta.dev(), meta.ino()))
    }
}

/// A worker whose held root was checked against one external store address.
pub(crate) struct CheckedWorkspaceWorker {
    worker: SharedWorkspaceWorker,
    root: PathBuf,
    sessions: PathBuf,
}

impl CheckedWorkspaceWorker {
    pub(crate) fn worker(&self) -> SharedWorkspaceWorker {
        Arc::clone(&self.worker)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn sessions(&self) -> &Path {
        &self.sessions
    }
}

/// Owns the held root and, once started, the worker and its private pipes.
/// The lazy constructor performs no I/O. A failed startup is permanent.
pub struct WorkspaceWorker {
    state: Option<WorkerState>,
}
enum WorkerState {
    Unstarted(File),
    Running(RunningWorker),
    Failed(io::ErrorKind, String),
}
impl WorkspaceWorker {
    pub fn from_root(root: File) -> Self {
        Self {
            state: Some(WorkerState::Unstarted(root)),
        }
    }
    /// Eagerly start the same executable and wait for full confinement.
    pub fn spawn(root: &File) -> io::Result<Self> {
        Ok(Self {
            state: Some(WorkerState::Running(RunningWorker::spawn(root)?)),
        })
    }
    fn running(&mut self) -> Result<&mut RunningWorker, WorkerError> {
        if matches!(self.state.as_ref(), Some(WorkerState::Unstarted(_))) {
            let Some(WorkerState::Unstarted(root)) = self.state.take() else {
                unreachable!()
            };
            match RunningWorker::spawn(&root) {
                Ok(worker) => self.state = Some(WorkerState::Running(worker)),
                Err(error) => {
                    self.state = Some(WorkerState::Failed(error.kind(), error.to_string()));
                    return Err(WorkerError::Operation(error));
                }
            }
        }
        match self.state.as_mut().expect("worker state") {
            WorkerState::Running(worker) => Ok(worker),
            WorkerState::Failed(kind, message) => Err(WorkerError::Operation(io::Error::new(
                *kind,
                message.clone(),
            ))),
            WorkerState::Unstarted(_) => unreachable!(),
        }
    }
    /// `None` denotes absence, not an empty file.
    pub fn read(&mut self, path: &Path) -> Result<Option<Vec<u8>>, WorkerError> {
        self.running()?.read(path)
    }
    /// A new prepare invalidates the previous ticket, including after cancellation.
    pub fn prepare(&mut self, path: &Path) -> Result<(Ticket, Option<Vec<u8>>), WorkerError> {
        self.running()?.prepare(path)
    }
    /// Returns the committed file's (device, inode), taken from the worker's own descriptor.
    pub fn commit(&mut self, ticket: Ticket, bytes: &[u8]) -> Result<(u64, u64), WorkerError> {
        self.running()?.commit(ticket, bytes)
    }
    pub fn delete(&mut self, ticket: Ticket) -> Result<(), WorkerError> {
        self.running()?.delete(ticket)
    }
    pub fn abort(&mut self, ticket: Ticket) -> Result<(), WorkerError> {
        self.running()?.abort(ticket)
    }
    /// Terminate and reap the worker; a timeout means reaping continues in the background.
    pub fn stop(mut self) -> io::Result<Option<std::process::ExitStatus>> {
        match self.state.take().expect("worker state") {
            WorkerState::Running(worker) => worker.stop().map(Some),
            _ => Ok(None),
        }
    }
}

struct RunningWorker {
    child: Option<Child>,
    input: Option<ChildStdin>,
    output: ChildStdout,
    live: Option<[u8; 16]>,
    broken: bool,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn protocol(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn path_bytes(path: &Path) -> io::Result<&[u8]> {
    let text = path.to_str().ok_or_else(|| invalid("path is not UTF-8"))?;
    if text.is_empty()
        || text.len() > MAX_PATH
        || text.as_bytes().contains(&0)
        || path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        || path.file_name().is_none()
    {
        return Err(invalid("invalid workspace-relative file path"));
    }
    Ok(text.as_bytes())
}
// The CLI restores SIGPIPE to its default disposition. Block it on this thread
// while using pipes so a dead worker is an error instead of killing the parent.
struct PipeSignalGuard {
    previous: libc::sigset_t,
    pending_before: bool,
}
impl PipeSignalGuard {
    fn new() -> io::Result<Self> {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGPIPE);
            let result = libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous);
            if result != 0 {
                return Err(io::Error::from_raw_os_error(result));
            }
            let mut pending: libc::sigset_t = std::mem::zeroed();
            if libc::sigpending(&mut pending) != 0 {
                let error = io::Error::last_os_error();
                libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
                return Err(error);
            }
            Ok(Self {
                previous,
                pending_before: libc::sigismember(&pending, libc::SIGPIPE) == 1,
            })
        }
    }
}
impl Drop for PipeSignalGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.pending_before {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGPIPE);
                let timeout = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                };
                libc::sigtimedwait(&set, std::ptr::null_mut(), &timeout);
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut());
        }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "workspace worker deadline expired")
}

fn set_nonblocking(fd: i32) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct DeadlinePipe<'a, T> {
    pipe: &'a mut T,
    deadline: Instant,
}

impl<T: AsRawFd> DeadlinePipe<'_, T> {
    fn ready(&self, events: libc::c_short) -> io::Result<()> {
        loop {
            let remaining = self
                .deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(timed_out)?;
            if remaining.is_zero() {
                return Err(timed_out());
            }
            let millis = remaining
                .as_millis()
                .saturating_add(1)
                .min(i32::MAX as u128) as i32;
            let mut fd = libc::pollfd {
                fd: self.pipe.as_raw_fd(),
                events,
                revents: 0,
            };
            let result = unsafe { libc::poll(&mut fd, 1, millis) };
            if result > 0 {
                if Instant::now() >= self.deadline {
                    return Err(timed_out());
                }
                return Ok(());
            }
            if result == 0 {
                continue;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

impl<T: Read + AsRawFd> Read for DeadlinePipe<'_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            self.ready(libc::POLLIN)?;
            match self.pipe.read(bytes) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                result => return result,
            }
        }
    }
}

impl<T: Write + AsRawFd> Write for DeadlinePipe<'_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            self.ready(libc::POLLOUT)?;
            match self.pipe.write(bytes) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                result => return result,
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// A child stuck in uninterruptible filesystem I/O may not exit after SIGKILL.
// Never wait for it on a Tokio worker or blocking-pool thread.
fn reap_in_background(mut child: Child) -> io::Result<()> {
    std::thread::Builder::new()
        .name("workspace-reaper".into())
        .spawn(move || {
            if let Err(error) = child.wait() {
                eprintln!("workspace worker background reap failed: {error}");
            }
        })
        .map(|_| ())
}

impl RunningWorker {
    /// Spawn the current executable, inheriting the held directory object as
    /// cwd, not its pathname. Failure to fully enforce confinement is fatal.
    pub fn spawn(root: &File) -> io::Result<Self> {
        let deadline = Instant::now() + EXCHANGE_TIMEOUT;
        // Keep the fd above stdio even if the parent has closed standard fds.
        let fd = unsafe { libc::fcntl(root.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let root = unsafe { File::from_raw_fd(fd) };
        // Command::spawn itself waits for exec and fchdir can block in the kernel.
        // Detach that wait as well; a late result drops and terminates its child.
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("workspace-launch".into())
            .spawn(move || {
                let result = Self::launch(root, deadline);
                let _ = send.send(result);
            })?;
        receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|e| match e {
                std::sync::mpsc::RecvTimeoutError::Timeout => timed_out(),
                std::sync::mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "workspace launcher stopped")
                }
            })?
    }

    fn launch(root: File, deadline: Instant) -> io::Result<Self> {
        if !root.metadata()?.is_dir() {
            return Err(invalid("workspace root is not a directory"));
        }
        // Resolved by the forked child at exec, so the object is the actual
        // running executable, not a replaceable current_exe() pathname.
        let mut command = Command::new("/proc/self/exe");
        command
            .arg(SENTINEL)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Only async-signal-safe syscalls are used between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(root.as_raw_fd()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // CLOSE_RANGE_CLOEXEC: leave Rust's exec-error pipe available
                // until exec, while preventing all ambient fds from surviving it.
                if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 4u32) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        let mut worker = Self {
            child: Some(child),
            input: Some(input),
            output,
            live: None,
            broken: false,
        };
        set_nonblocking(worker.input.as_ref().expect("piped stdin").as_raw_fd())?;
        set_nonblocking(worker.output.as_raw_fd())?;
        receive_status(&mut DeadlinePipe {
            pipe: &mut worker.output,
            deadline,
        })??;
        Ok(worker)
    }

    fn exchange<T>(
        &mut self,
        mutation: bool,
        f: impl FnOnce(
            &mut DeadlinePipe<'_, ChildStdin>,
            &mut DeadlinePipe<'_, ChildStdout>,
        ) -> io::Result<io::Result<T>>,
    ) -> Result<T, WorkerError> {
        if self.broken {
            return Err(WorkerError::Transport {
                source: io::Error::new(io::ErrorKind::BrokenPipe, "worker transport is closed"),
                outcome_uncertain: false,
            });
        }
        let _signal_guard = PipeSignalGuard::new().map_err(WorkerError::Operation)?;
        let deadline = Instant::now() + EXCHANGE_TIMEOUT;
        let mut input = DeadlinePipe {
            pipe: self.input.as_mut().expect("live worker input"),
            deadline,
        };
        let mut output = DeadlinePipe {
            pipe: &mut self.output,
            deadline,
        };
        match f(&mut input, &mut output) {
            Ok(result) => result.map_err(WorkerError::Operation),
            Err(source) => {
                self.broken = true;
                self.input.take();
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                }
                Err(WorkerError::Transport {
                    source,
                    outcome_uncertain: mutation,
                })
            }
        }
    }

    /// `None` means the requested file was absent; `Some([])` is an empty file.
    pub fn read(&mut self, path: &Path) -> Result<Option<Vec<u8>>, WorkerError> {
        let path = path_bytes(path).map_err(WorkerError::Operation)?;
        self.exchange(false, |input, output| {
            header(input, READ, &[0; 16], path)?;
            match receive_status(output)? {
                Err(e) => Ok(Err(e)),
                Ok(()) => Ok(Ok(receive_optional(output)?)),
            }
        })
    }

    /// Resolve and hold a target, invalidating any previously prepared ticket.
    /// This also recovers from a caller abandoned after a successful prepare.
    pub fn prepare(&mut self, path: &Path) -> Result<(Ticket, Option<Vec<u8>>), WorkerError> {
        let path = path_bytes(path).map_err(WorkerError::Operation)?;
        self.live = None;
        let (ticket, original) = self.exchange(false, |input, output| {
            header(input, PREPARE, &[0; 16], path)?;
            match receive_status(output)? {
                Err(e) => Ok(Err(e)),
                Ok(()) => {
                    let mut ticket = [0; 16];
                    output.read_exact(&mut ticket)?;
                    Ok(Ok((ticket, receive_optional(output)?)))
                }
            }
        })?;
        self.live = Some(ticket);
        Ok((Ticket(ticket), original))
    }

    fn consume(&mut self, ticket: Ticket, op: u8, bytes: Option<&[u8]>) -> Result<(), WorkerError> {
        if self.live != Some(ticket.0) {
            return Err(WorkerError::Operation(invalid(
                "ticket does not identify this prepared target",
            )));
        }
        self.live = None;
        self.exchange(op != ABORT, |input, output| {
            header(input, op, &ticket.0, &[])?;
            if let Some(bytes) = bytes {
                send_chunks(input, bytes)?;
            }
            receive_status(output)
        })
    }
    pub fn commit(&mut self, ticket: Ticket, bytes: &[u8]) -> Result<(u64, u64), WorkerError> {
        if bytes.len() > WORKSPACE_FILE_LIMIT {
            return Err(WorkerError::Operation(protocol(
                "file exceeds workspace limit",
            )));
        }
        if self.live != Some(ticket.0) {
            return Err(WorkerError::Operation(invalid(
                "ticket does not identify this prepared target",
            )));
        }
        self.live = None;
        self.exchange(true, |input, output| {
            header(input, COMMIT, &ticket.0, &[])?;
            send_chunks(input, bytes)?;
            match receive_status(output)? {
                Err(e) => Ok(Err(e)),
                Ok(()) if !cfg!(feature = "lsp-diagnostics") => Ok(Ok((0, 0))),
                Ok(()) => {
                    // The worker follows a successful commit with the identity it read from
                    // the file descriptor it wrote (only in builds with `lsp-diagnostics`).
                    let mut identity = [0; 16];
                    output.read_exact(&mut identity)?;
                    let (dev, ino) = identity.split_at(8);
                    Ok(Ok((
                        u64::from_le_bytes(dev.try_into().expect("8 bytes")),
                        u64::from_le_bytes(ino.try_into().expect("8 bytes")),
                    )))
                }
            }
        })
    }
    pub fn delete(&mut self, ticket: Ticket) -> Result<(), WorkerError> {
        self.consume(ticket, DELETE, None)
    }
    pub fn abort(&mut self, ticket: Ticket) -> Result<(), WorkerError> {
        self.consume(ticket, ABORT, None)
    }
    pub fn stop(mut self) -> io::Result<std::process::ExitStatus> {
        self.input.take();
        let child = self.child.as_mut().expect("owned worker child");
        if let Some(status) = child.try_wait()? {
            self.child.take();
            return Ok(status);
        }
        child.kill()?;
        let deadline = Instant::now() + REAP_TIMEOUT;
        loop {
            if let Some(status) = self
                .child
                .as_mut()
                .expect("owned worker child")
                .try_wait()?
            {
                self.child.take();
                return Ok(status);
            }
            if Instant::now() >= deadline {
                let child = self.child.take().expect("owned worker child");
                reap_in_background(child)?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "worker termination pending; background reaper owns child",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for RunningWorker {
    fn drop(&mut self) {
        self.input.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            if let Err(error) = reap_in_background(child) {
                eprintln!("workspace worker could not start background reaper: {error}");
            }
        }
    }
}

fn header(w: &mut impl Write, op: u8, ticket: &[u8; 16], path: &[u8]) -> io::Result<()> {
    let len = u32::try_from(path.len()).map_err(|_| invalid("path too long"))?;
    w.write_all(&[op])?;
    w.write_all(ticket)?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(path)
}
fn send_chunks(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    for chunk in bytes.chunks(CHUNK) {
        w.write_all(&(chunk.len() as u32).to_le_bytes())?;
        w.write_all(chunk)?;
    }
    w.write_all(&0u32.to_le_bytes())
}
fn receive_chunks(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut result = Vec::new();
    loop {
        let mut len = [0; 4];
        r.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 {
            return Ok(result);
        }
        if len > CHUNK {
            return Err(protocol("oversized chunk"));
        }
        let old = result.len();
        let total = old
            .checked_add(len)
            .ok_or_else(|| protocol("file too large"))?;
        if total > WORKSPACE_FILE_LIMIT {
            return Err(protocol("file exceeds workspace limit"));
        }
        result
            .try_reserve(len)
            .map_err(|_| protocol("file too large"))?;
        result.resize(total, 0);
        r.read_exact(&mut result[old..])?;
    }
}
fn send_optional(w: &mut impl Write, bytes: Option<&[u8]>) -> io::Result<()> {
    match bytes {
        None => w.write_all(&[0]),
        Some(bytes) => {
            w.write_all(&[1])?;
            send_chunks(w, bytes)
        }
    }
}
fn receive_optional(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut flag = [0];
    r.read_exact(&mut flag)?;
    match flag[0] {
        0 => Ok(None),
        1 => Ok(Some(receive_chunks(r)?)),
        _ => Err(protocol("invalid presence flag")),
    }
}
// Positive values are OS errors; negative values encode common non-OS kinds.
fn error_code(e: &io::Error) -> i32 {
    e.raw_os_error()
        .filter(|n| *n > 0)
        .unwrap_or(match e.kind() {
            io::ErrorKind::NotFound => -1,
            io::ErrorKind::PermissionDenied => -2,
            io::ErrorKind::AlreadyExists => -3,
            io::ErrorKind::InvalidInput => -4,
            io::ErrorKind::Unsupported => -5,
            io::ErrorKind::InvalidData => -7,
            _ => -6,
        })
}
fn send_status(w: &mut impl Write, result: &io::Result<()>) -> io::Result<()> {
    let code = match result {
        Ok(()) => 0,
        Err(e) => error_code(e),
    };
    w.write_all(&code.to_le_bytes())
}
fn receive_status(r: &mut impl Read) -> io::Result<io::Result<()>> {
    let mut code = [0; 4];
    r.read_exact(&mut code)?;
    let code = i32::from_le_bytes(code);
    if code == 0 {
        return Ok(Ok(()));
    }
    if code > 0 {
        return Ok(Err(io::Error::from_raw_os_error(code)));
    }
    let kind = match code {
        -1 => io::ErrorKind::NotFound,
        -2 => io::ErrorKind::PermissionDenied,
        -3 => io::ErrorKind::AlreadyExists,
        -4 => io::ErrorKind::InvalidInput,
        -5 => io::ErrorKind::Unsupported,
        -6 => io::ErrorKind::Other,
        -7 => io::ErrorKind::InvalidData,
        _ => return Err(protocol("invalid status")),
    };
    Ok(Err(io::Error::new(
        kind,
        "workspace worker operation failed",
    )))
}
fn random_ticket() -> io::Result<[u8; 16]> {
    let mut ticket = [0; 16];
    let mut used = 0;
    while used < ticket.len() {
        let n =
            unsafe { libc::getrandom(ticket[used..].as_mut_ptr().cast(), ticket.len() - used, 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "getrandom returned no bytes",
            ));
        }
        used += n as usize;
    }
    Ok(ticket)
}

/// Dispatch only the exact private argv shape, before runtime initialization.
pub fn is_worker_invocation() -> bool {
    let mut args = std::env::args_os();
    args.next();
    args.next().as_deref() == Some(OsStr::new(SENTINEL)) && args.next().is_none()
}

/// The first operation is opening and confining the inherited cwd object. No
/// request bytes are processed until full enforcement succeeds.
pub fn run_worker() -> io::Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let authority = WorkspaceAuthority::open_worker_root();
    let bootstrap = match &authority {
        Ok(_) => Ok(()),
        Err(e) => Err(match e.raw_os_error() {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::new(e.kind(), e.to_string()),
        }),
    };
    send_status(&mut output, &bootstrap)?;
    output.flush()?;
    let authority = authority?;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut held: Option<([u8; 16], ResolvedFile)> = None;
    loop {
        let mut op = [0; 1];
        match input.read(&mut op) {
            Ok(0) => return Ok(()),
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        let mut ticket = [0; 16];
        let mut len = [0; 4];
        input.read_exact(&mut ticket)?;
        input.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_PATH {
            return Err(protocol("oversized path"));
        }
        let mut path = vec![0; len];
        input.read_exact(&mut path)?;
        match op[0] {
            READ | PREPARE => {
                if ticket != [0; 16] {
                    return Err(protocol("unexpected ticket"));
                }
                let text = std::str::from_utf8(&path).map_err(|_| protocol("path is not UTF-8"))?;
                let path = Path::new(text);
                path_bytes(path)?;
                if op[0] == READ {
                    let result = match authority.open_read(path) {
                        Ok(file) => {
                            let mut bytes = Vec::new();
                            match file
                                .take((WORKSPACE_FILE_LIMIT + 1) as u64)
                                .read_to_end(&mut bytes)
                            {
                                Ok(_) if bytes.len() > WORKSPACE_FILE_LIMIT => {
                                    Err(protocol("file exceeds workspace limit"))
                                }
                                Ok(_) => Ok(Some(bytes)),
                                Err(e) => Err(e),
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                        Err(e) => Err(e),
                    };
                    match result {
                        Ok(bytes) => {
                            send_status(&mut output, &Ok(()))?;
                            send_optional(&mut output, bytes.as_deref())?;
                        }
                        Err(e) => send_status(&mut output, &Err(e))?,
                    }
                } else {
                    held = None;
                    let result = authority
                        .resolve_file(path)
                        .and_then(|file| random_ticket().map(|t| (t, file)));
                    match result {
                        Ok((t, file)) => {
                            send_status(&mut output, &Ok(()))?;
                            output.write_all(&t)?;
                            send_optional(&mut output, file.original())?;
                            held = Some((t, file));
                        }
                        Err(e) => send_status(&mut output, &Err(e))?,
                    }
                }
            }
            COMMIT | DELETE | ABORT => {
                if len != 0 {
                    return Err(protocol("unexpected path"));
                }
                // Drain and validate the entire body before any mutation.
                let bytes = if op[0] == COMMIT {
                    Some(receive_chunks(&mut input)?)
                } else {
                    None
                };
                let result = match held.take() {
                    Some((t, file)) if t == ticket => match op[0] {
                        COMMIT => file
                            .commit(bytes.as_deref().expect("commit body"))
                            .map(Some),
                        DELETE => file.delete().map(|()| None),
                        _ => Ok(None),
                    },
                    Some(pair) => {
                        held = Some(pair);
                        Err(invalid("invalid ticket"))
                    }
                    None => Err(invalid("no prepared target")),
                };
                let (status, identity) = match result {
                    Ok(identity) => (Ok(()), identity),
                    Err(e) => (Err(e), None),
                };
                send_status(&mut output, &status)?;
                if let (true, Some((dev, ino))) = (
                    op[0] == COMMIT && cfg!(feature = "lsp-diagnostics"),
                    identity,
                ) {
                    output.write_all(&dev.to_le_bytes())?;
                    output.write_all(&ino.to_le_bytes())?;
                }
            }
            _ => return Err(protocol("unknown operation")),
        }
        output.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::sandbox::{SandboxAdapterKind, SandboxError, SandboxPolicy};
    use crate::domain::ports::{SandboxManager, WorkspaceAuthority};

    struct Foreign;
    impl WorkspaceAuthority for Foreign {}

    /// A sandbox that hands out whatever authority it was built with.
    struct Handing(Option<Box<dyn WorkspaceAuthority>>);

    #[async_trait::async_trait]
    impl SandboxManager for Handing {
        fn kind(&self) -> SandboxAdapterKind {
            SandboxAdapterKind::NoOp
        }

        fn workspace_binding(&self) -> Option<&dyn WorkspaceAuthority> {
            self.0.as_deref()
        }

        async fn apply(
            &self,
            _cmd: &mut tokio::process::Command,
            _policy: &SandboxPolicy,
        ) -> Result<(), SandboxError> {
            Ok(())
        }
    }

    #[test]
    fn no_authority_means_the_workspace_is_not_enforced() {
        assert!(WorkspaceBinding::of(&Handing(None)).is_none());
    }

    #[test]
    fn the_binding_is_found_behind_the_reference() {
        let root = std::fs::File::open(".").unwrap();
        let binding = WorkspaceBinding::new(PathBuf::from("."), root).unwrap();
        let sandbox = Handing(Some(Box::new(binding)));
        let found = WorkspaceBinding::of(&sandbox).expect("a binding");
        assert_eq!(found.path(), Path::new("."));
    }

    #[test]
    #[should_panic(expected = "not a WorkspaceBinding")]
    fn an_authority_of_another_type_fails_closed() {
        let sandbox = Handing(Some(Box::new(Foreign)));
        let _ = WorkspaceBinding::of(&sandbox);
    }
}
