//! The confined hook runner and its process owner (Story 23.2a, AC2, AC3, AC5, AC6).
//!
//! One [`ConfinedHookRunner`] serves one turn. A run is owned by a task of its own
//! that holds the turn's cleanup permits from before any child exists until the
//! process tree is proved gone and the output drained: a dropped caller, a
//! cancellation, a deadline or a failed launch changes *when* the owner stops the
//! tree, never *whether* it does. The result of a run is returned only after that
//! settlement, and a check that could not be confined is never run.
//!
//! Containment: the check is the leader of its own process group, under the strict
//! hook profile (Landlock filesystem, network and signal scoping, plus a seccomp
//! filter that closes sockets, IPC and the calls a descendant would need to leave the
//! group). The group is signalled while the leader is still unreaped, so its id cannot
//! have been recycled; the leader is reaped next, and only then is the group probed.

use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::registry::{HookRegistration, HookRegistry, ResultProtocol};
use crate::adapters::stop_signal::{CHILD_CLEANUP, ChildCleanupBarrier};
use crate::domain::models::hooks::{
    HookAdmission, HookEvidence, HookFailure, HookOutcome, HookPhase, HookRefusal, HookRequest,
};
use crate::domain::models::sandbox::{DocumentGrant, HookProfile};
use crate::domain::ports::{HookRunner, HookUnsettled, SandboxManager};

/// The runner's own limit, applied through admission, execution, drain and cleanup.
pub const RUN_LIMIT: Duration = Duration::from_secs(30);
/// Bytes retained per output stream (two streams stay well inside the 8 KiB feedback cap).
const STREAM_CAP: usize = 3 * 1024;
/// How long cleanup steps are awaited before the outcome is reported as uncertain.
const SETTLE_STEP: Duration = Duration::from_secs(5);
/// How long `stop_and_join` waits before saying cleanup has not happened.
const JOIN_BOUND: Duration = Duration::from_secs(15);
/// The fixed environment of a check.
const FIXED_PATH: &str = "/usr/bin:/bin";

/// The runner for one turn.
pub struct ConfinedHookRunner {
    registry: HookRegistry,
    sandbox: Arc<dyn SandboxManager>,
    workspace: PathBuf,
    workspace_id: (u64, u64),
    protected: Vec<PathBuf>,
    barrier: ChildCleanupBarrier,
    limit: Duration,
}

impl ConfinedHookRunner {
    /// `workspace` is the canonical designated workspace; its object identity is
    /// taken now and compared with the sandbox's held binding at every launch.
    pub fn new(
        registry: HookRegistry,
        sandbox: Arc<dyn SandboxManager>,
        workspace: PathBuf,
        protected: Vec<PathBuf>,
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(&workspace)?;
        Ok(Self {
            registry,
            sandbox,
            workspace_id: (meta.dev(), meta.ino()),
            workspace,
            protected,
            barrier: ChildCleanupBarrier::default(),
            limit: RUN_LIMIT,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_limit(mut self, limit: Duration) -> Self {
        self.limit = limit;
        self
    }
}

#[async_trait]
impl HookRunner for ConfinedHookRunner {
    fn is_registered(&self, phase: HookPhase) -> bool {
        self.registry.get(phase).is_some()
    }

    async fn run(&self, request: HookRequest) -> HookOutcome {
        let Some(registration) = self.registry.get(request.phase).cloned() else {
            return HookOutcome::NotConfigured;
        };
        // Admission: both the turn's own barrier and the front door's (when the turn runs
        // under one) must accept the owner before anything can exist.
        let Some(own) = self.barrier.register() else {
            return HookOutcome::Cancelled;
        };
        let front = CHILD_CLEANUP.try_with(Clone::clone).ok();
        let front_permit = match &front {
            Some(barrier) => match barrier.register() {
                Some(permit) => Some(permit),
                None => return HookOutcome::Cancelled,
            },
            None => None,
        };
        let run_cancel = CancellationToken::new();
        let abandoned = run_cancel.clone().drop_guard();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let owned = Owned {
            registration,
            sandbox: Arc::clone(&self.sandbox),
            workspace: self.workspace.clone(),
            workspace_id: self.workspace_id,
            protected: self.protected.clone(),
            bound: bound_for(self.limit, request.deadline),
            request,
            run_cancel,
            own_stop: self.barrier.stop_token(),
            front_stop: front.as_ref().map(ChildCleanupBarrier::stop_token),
        };
        // The owner outlives this future: it holds the permits until settlement.
        tokio::spawn(async move {
            let _own = own;
            let _front = front_permit;
            owned.execute(tx).await;
        });
        let outcome = rx
            .await
            .unwrap_or(HookOutcome::InfrastructureFailed(HookFailure::Internal(
                "the hook owner ended without a result",
            )));
        // Delivered: the owner has already settled (or reported why it could not).
        let _ = abandoned.disarm();
        outcome
    }

    async fn stop_and_join(&self) -> Result<(), HookUnsettled> {
        match tokio::time::timeout(JOIN_BOUND, self.barrier.close_and_wait()).await {
            Ok(()) => Ok(()),
            Err(_) => Err(HookUnsettled {
                outstanding: self.barrier.outstanding(),
            }),
        }
    }
}

fn bound_for(limit: Duration, inherited: Option<Instant>) -> Instant {
    let own = Instant::now() + limit;
    inherited.map_or(own, |inherited| inherited.min(own))
}

/// Everything one owned run needs; moved into the owner task.
struct Owned {
    registration: HookRegistration,
    sandbox: Arc<dyn SandboxManager>,
    workspace: PathBuf,
    workspace_id: (u64, u64),
    protected: Vec<PathBuf>,
    bound: Instant,
    request: HookRequest,
    run_cancel: CancellationToken,
    own_stop: CancellationToken,
    front_stop: Option<CancellationToken>,
}

enum End {
    Exited,
    Cancelled,
    Deadline,
}

impl Owned {
    fn cancelled(&self) -> bool {
        self.run_cancel.is_cancelled()
            || self.request.cancel.is_cancelled()
            || self.own_stop.is_cancelled()
            || self
                .front_stop
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }

    async fn cancel_signal(&self) {
        tokio::select! {
            _ = self.run_cancel.cancelled() => {}
            _ = self.request.cancel.cancelled() => {}
            _ = self.own_stop.cancelled() => {}
            _ = async {
                match &self.front_stop {
                    Some(stop) => stop.cancelled().await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    }

    async fn execute(self, tx: tokio::sync::oneshot::Sender<HookOutcome>) {
        let mut tx = Some(tx);
        let mut send = move |outcome: HookOutcome| {
            if let Some(tx) = tx.take() {
                let _ = tx.send(outcome);
            }
        };
        if self.cancelled() {
            return send(HookOutcome::Cancelled);
        }
        if Instant::now() >= self.bound {
            return send(HookOutcome::InfrastructureFailed(
                HookFailure::DeadlineExceeded,
            ));
        }
        let prepared = match self.prepare().await {
            Ok(prepared) => prepared,
            Err(outcome) => return send(outcome),
        };
        let Prepared {
            mut command,
            verdict_read,
            verdict_write,
        } = prepared;
        let sandbox = Arc::clone(&self.sandbox);
        let profile = self.profile();
        let applied = tokio::time::timeout_at(
            self.bound,
            sandbox.apply_hook_profile(&mut command, &profile),
        )
        .await;
        match applied {
            Err(_) => {
                return send(HookOutcome::InfrastructureFailed(
                    HookFailure::DeadlineExceeded,
                ));
            }
            Ok(Err(error)) => {
                return send(HookOutcome::Refused(HookRefusal::ConfinementUnavailable(
                    bounded(&error.to_string(), 240),
                )));
            }
            Ok(Ok(())) => {}
        }
        // The admission instant: cancellation, closure and the live admission facts are
        // evaluated here, with nothing awaited before the spawn. A concurrent closure or
        // a mode, restriction or taint change wins over a not-yet-admitted spawn.
        if self.cancelled() {
            return send(HookOutcome::Cancelled);
        }
        if let HookAdmission::Ineligible(why) = (self.request.admission)() {
            return send(HookOutcome::NotApplicable(why));
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return send(if error.raw_os_error() == Some(libc::EPERM) {
                    HookOutcome::Refused(HookRefusal::ConfinementUnavailable(
                        "the kernel did not fully enforce the restriction".into(),
                    ))
                } else {
                    HookOutcome::InfrastructureFailed(HookFailure::StartFailed(
                        "the registered executable could not be started under confinement; \
                         check that `read_paths` grants its loader and libraries",
                    ))
                });
            }
        };
        // From here a child exists: every return path settles it first.
        drop(verdict_write);
        drop(command);
        let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) else {
            // Already reaped by someone else: nothing is left to own.
            return send(HookOutcome::InfrastructureFailed(HookFailure::Internal(
                "the hook leader was not available",
            )));
        };
        // Last-resort backstop: if this owner is dropped (runtime teardown) before it settled, the
        // whole process GROUP is killed, not only the leader `kill_on_drop` reaches. Disarmed once
        // the group is proved gone (its id could be recycled after that).
        let mut backstop = GroupBackstop(Some(pid));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut drains = Drains::new(tokio::spawn(drain(stdout)), tokio::spawn(drain(stderr)));

        let end = tokio::select! {
            biased;
            _ = self.cancel_signal() => End::Cancelled,
            _ = tokio::time::sleep_until(self.bound) => End::Deadline,
            _ = leader_exited(pid) => End::Exited,
        };
        // The group is signalled while the leader is still unreaped (an unreaped leader
        // keeps the group id from being recycled), then the leader is reaped.
        kill_group(pid);
        // The identity is released for signalling now: from here the unreaped leader is all that
        // reserves the group id, so the drop backstop must never fire on it again.
        backstop.0 = None;
        // A leader that does not reap at once (it is still pinning the group) is signalled and
        // waited for again before the group is probed: a zombie keeps the group alive.
        let mut status = None;
        for _ in 0..3 {
            if let Ok(Ok(done)) = tokio::time::timeout(SETTLE_STEP, child.wait()).await {
                status = Some(done);
                break;
            }
            kill_group(pid);
        }
        let group_gone = wait_group_gone(pid, SETTLE_STEP).await;
        let output = drains.join(SETTLE_STEP).await;
        let verdict = verdict_read.map(read_verdict);
        let settled = status.is_some() && group_gone && output.is_some();
        let cancelled_late = self.cancelled();
        let outcome = if !settled {
            HookOutcome::InfrastructureFailed(HookFailure::CleanupUncertain)
        } else if matches!(end, End::Cancelled) || cancelled_late {
            HookOutcome::Cancelled
        } else if matches!(end, End::Deadline) || Instant::now() >= self.bound {
            // Time crossing the bound, even during cleanup, is never a pass or a failure.
            HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded)
        } else {
            classify(
                self.registration.protocol,
                status,
                output.unwrap_or_default(),
                verdict,
            )
        };
        send(outcome);
        if !settled {
            // Irrecoverable uncertainty stays owned: the permits are held until the group
            // is gone and the output pipes closed, never released on a guess.
            while !wait_group_gone(pid, Duration::from_millis(500)).await {}
            while drains.join(Duration::from_secs(3600)).await.is_none() && !drains.failed() {}
        }
    }

    fn profile(&self) -> HookProfile {
        let grant = |object: &crate::adapters::trusted_fs::TrustedObject| DocumentGrant {
            path: object.path.clone(),
            dev: object.dev,
            ino: object.ino,
        };
        let mut read_paths = vec![grant(&self.registration.command)];
        read_paths.extend(self.registration.read_paths.iter().map(grant));
        HookProfile {
            workspace: self.workspace.clone(),
            workspace_dev: self.workspace_id.0,
            workspace_ino: self.workspace_id.1,
            read_paths,
        }
    }

    /// The blocking part of startup, under the call's deadline: pin the executable,
    /// prove the workspace shares no object with protected locations, build the command
    /// and the private verdict pipe.
    async fn prepare(&self) -> Result<Prepared, HookOutcome> {
        let registration = self.registration.clone();
        let workspace = self.workspace.clone();
        let workspace_id = self.workspace_id;
        let protected = self.protected.clone();
        let result = tokio::time::timeout_at(
            self.bound,
            tokio::task::spawn_blocking(move || {
                prepare_blocking(&registration, &workspace, workspace_id, &protected)
            }),
        )
        .await;
        match result {
            Err(_) => Err(HookOutcome::InfrastructureFailed(
                HookFailure::DeadlineExceeded,
            )),
            Ok(Err(_)) => Err(HookOutcome::InfrastructureFailed(HookFailure::Internal(
                "startup preparation failed",
            ))),
            Ok(Ok(result)) => result,
        }
    }
}

struct Prepared {
    command: Command,
    verdict_read: Option<OwnedFd>,
    verdict_write: Option<OwnedFd>,
}

fn prepare_blocking(
    registration: &HookRegistration,
    workspace: &std::path::Path,
    workspace_id: (u64, u64),
    protected: &[PathBuf],
) -> Result<Prepared, HookOutcome> {
    use std::os::unix::fs::MetadataExt as _;
    // The program is exec'd by path, so its identity and content are pinned: the object
    // at the path must still be the validated one, with the recorded digest, now.
    let pinned = registration.command.digest;
    let verified = crate::adapters::trusted_fs::executable_digest(&registration.command).ok();
    if pinned.is_none() || verified != pinned {
        return Err(HookOutcome::Refused(HookRefusal::ExecutableChanged));
    }
    match std::fs::metadata(workspace) {
        Ok(meta) if (meta.dev(), meta.ino()) == workspace_id => {}
        _ => {
            return Err(HookOutcome::Refused(HookRefusal::WorkspaceNotBound(
                "the workspace object changed",
            )));
        }
    }
    // Landlock grants are a union: a workspace that is, contains or aliases a protected
    // location cannot have it carved out, so the check does not run.
    if protected
        .iter()
        .any(|path| crate::infrastructure::sandbox::shares_object(path, workspace))
    {
        return Err(HookOutcome::Refused(
            HookRefusal::WorkspaceOverlapsProtected,
        ));
    }

    let mut command = Command::new(&registration.command.path);
    command
        .args(&registration.args)
        .env_clear()
        .env("PATH", FIXED_PATH)
        .env("LC_ALL", "C")
        .env("TMPDIR", workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);

    let (verdict_read, verdict_write) = if registration.protocol == ResultProtocol::DriverV1 {
        let (read, write) = verdict_pipe().map_err(|_| {
            HookOutcome::InfrastructureFailed(HookFailure::Internal(
                "the verdict pipe could not be created",
            ))
        })?;
        (Some(read), Some(write))
    } else {
        (None, None)
    };
    let verdict_fd = verdict_write.as_ref().map(AsRawFd::as_raw_fd);
    // RLIMIT_NPROC counts every process of the user, so the bound is "what the user runs now
    // plus a margin": a fork bomb is stopped without starving the check on a busy host.
    let process_cap = user_process_count().map_or(65_536, |count| count + 1024);
    // SAFETY: runs after fork, before exec. CLOSE_RANGE_CLOEXEC marks every descriptor above
    // stderr close-on-exec (leaving Rust's exec-error pipe usable until exec), so no file,
    // socket or launch handle rustain inherited survives into the check or its descendants.
    // Only the driver's private verdict writer is then placed on descriptor 3, the single
    // descriptor that survives. The sandbox's own pre-exec hooks run after this one. Only
    // syscalls are issued; every error is a raw errno.
    unsafe {
        command.pre_exec(move || {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 4u32) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Per-check resource bounds (the filter lets a process change only its own limits,
            // and this runs before it is installed): no core files, bounded address space, file
            // size and process count. Disk quota is not enforceable here (a residual risk).
            for (resource, limit) in [
                (libc::RLIMIT_CORE, 0u64),
                (libc::RLIMIT_AS, 8 << 30),
                (libc::RLIMIT_FSIZE, 1 << 30),
                (libc::RLIMIT_NPROC, process_cap),
            ] {
                let limit = libc::rlimit {
                    rlim_cur: limit as libc::rlim_t,
                    rlim_max: limit as libc::rlim_t,
                };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if let Some(fd) = verdict_fd {
                if fd == 3 {
                    if libc::fcntl(3, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(Prepared {
        command,
        verdict_read,
        verdict_write,
    })
}

/// Scheduling entities (processes and threads) on the host right now, from `/proc/loadavg`:
/// an upper bound of what the user's `RLIMIT_NPROC` counts.
fn user_process_count() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    text.split_whitespace()
        .nth(3)?
        .split('/')
        .nth(1)?
        .parse()
        .ok()
}

/// A private pipe: the read end is non-blocking and stays with the runner; both ends are
/// close-on-exec, so only the explicit `dup2` onto descriptor 3 reaches the driver.
fn verdict_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` holds two descriptors' worth of space.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: setting a status flag on an owned descriptor.
    if unsafe { libc::fcntl(read.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((read, write))
}

/// Resolves when `pid` has exited, without reaping it: the unreaped leader keeps its
/// process-group id from being recycled until the group has been signalled.
async fn leader_exited(pid: i32) {
    loop {
        // SAFETY: an all-zero `siginfo_t` is a valid out-parameter for `waitid`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: WNOWAIT | WNOHANG only observes the child's state.
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        // SAFETY: reading `si_pid` of a `siginfo_t` filled by `waitid`.
        if status != 0 || unsafe { info.si_pid() } != 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Kills the leader's whole group on drop while armed (see `execute`).
struct GroupBackstop(Option<i32>);

impl Drop for GroupBackstop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_group(pid);
        }
    }
}

fn kill_group(pid: i32) {
    // SAFETY: signalling the process group this runner created.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// After the leader was reaped, wait (bounded) until no member of its group is left.
/// Members are reparented, so the signal-0 probe is the only observable.
async fn wait_group_gone(pid: i32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        // SAFETY: signal 0 only probes for existence.
        if unsafe { libc::kill(-pid, 0) } != 0 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Read a stream to EOF, keeping only the first [`STREAM_CAP`] bytes: the pipe is always
/// emptied (the check never blocks on a full pipe) and retention is bounded.
async fn drain<R: tokio::io::AsyncRead + Unpin>(stream: Option<R>) -> Option<Captured> {
    let mut stream = stream?;
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                let room = STREAM_CAP.saturating_sub(bytes.len());
                if read > room {
                    truncated = true;
                }
                bytes.extend_from_slice(&buffer[..read.min(room)]);
            }
            Err(_) => return None,
        }
    }
    Some(Captured { bytes, truncated })
}

struct Drains {
    stdout: tokio::task::JoinHandle<Option<Captured>>,
    stderr: tokio::task::JoinHandle<Option<Captured>>,
    out: Option<Option<Captured>>,
    err: Option<Option<Captured>>,
}

impl Drains {
    fn new(
        stdout: tokio::task::JoinHandle<Option<Captured>>,
        stderr: tokio::task::JoinHandle<Option<Captured>>,
    ) -> Self {
        Self {
            stdout,
            stderr,
            out: None,
            err: None,
        }
    }

    /// Both streams to EOF within `within`; `None` when either failed or never closed.
    /// A stream that finished is remembered, so a later call never re-polls it.
    async fn join(&mut self, within: Duration) -> Option<HookEvidence> {
        let deadline = Instant::now() + within;
        if self.out.is_none() {
            let done = tokio::time::timeout_at(deadline, &mut self.stdout)
                .await
                .ok()?;
            self.out = Some(done.ok().flatten());
        }
        if self.err.is_none() {
            let done = tokio::time::timeout_at(deadline, &mut self.stderr)
                .await
                .ok()?;
            self.err = Some(done.ok().flatten());
        }
        let out = self.out.as_ref()?.as_ref()?;
        let err = self.err.as_ref()?.as_ref()?;
        Some(HookEvidence {
            stdout: sanitize(&out.bytes),
            stderr: sanitize(&err.bytes),
            truncated: out.truncated || err.truncated,
        })
    }
}

impl Drains {
    /// A stream ended in error: no amount of waiting will produce its output.
    fn failed(&self) -> bool {
        matches!(self.out, Some(None)) || matches!(self.err, Some(None))
    }
}

impl Drop for Drains {
    fn drop(&mut self) {
        self.stdout.abort();
        self.stderr.abort();
    }
}

/// What the verdict pipe held when the run settled.
enum Verdict {
    /// Exactly these bytes, then EOF.
    Record(Vec<u8>),
    /// More than the protocol allows, a writer still open, or a read error.
    Invalid,
}

fn read_verdict(read: OwnedFd) -> Verdict {
    let mut record = Vec::new();
    let mut buffer = [0u8; 8];
    loop {
        // SAFETY: reading into an owned buffer from an owned descriptor.
        let n = unsafe { libc::read(read.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        match n {
            0 => return Verdict::Record(record),
            n if n > 0 => {
                record.extend_from_slice(&buffer[..n as usize]);
                if record.len() > 2 {
                    return Verdict::Invalid;
                }
            }
            // EAGAIN: a writer is still open after settlement; anything else: an error.
            _ => return Verdict::Invalid,
        }
    }
}

/// Printable text only, lossy for invalid UTF-8; control characters other than newline
/// and tab are dropped so output can never carry terminal control sequences.
fn sanitize(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// One line, at most `max` characters, for a diagnostic.
fn bounded(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flat.trim().chars().take(max).collect()
}

fn classify(
    protocol: ResultProtocol,
    status: Option<std::process::ExitStatus>,
    evidence: HookEvidence,
    verdict: Option<Verdict>,
) -> HookOutcome {
    use std::os::unix::process::ExitStatusExt as _;
    let Some(status) = status else {
        return HookOutcome::InfrastructureFailed(HookFailure::CleanupUncertain);
    };
    let diagnostic = || {
        let source = if evidence.stderr.trim().is_empty() {
            &evidence.stdout
        } else {
            &evidence.stderr
        };
        bounded(source, 200)
    };
    if let Some(signal) = status.signal() {
        return HookOutcome::InfrastructureFailed(HookFailure::Signalled {
            signal,
            diagnostic: diagnostic(),
        });
    }
    let code = status.code().unwrap_or(-1);
    match protocol {
        ResultProtocol::Generic => {
            if code == 0 {
                HookOutcome::Passed
            } else {
                HookOutcome::InfrastructureFailed(HookFailure::UnclassifiedExit {
                    code,
                    diagnostic: diagnostic(),
                })
            }
        }
        ResultProtocol::DriverV1 => match verdict {
            Some(Verdict::Record(record)) => match (record.as_slice(), code) {
                (b"P", 0) => HookOutcome::Passed,
                (b"F", 1) => HookOutcome::QualityFailed(evidence),
                // No record: the driver never reached a verdict (startup or tool error).
                ([], code) if code != 0 => {
                    HookOutcome::InfrastructureFailed(HookFailure::UnclassifiedExit {
                        code,
                        diagnostic: diagnostic(),
                    })
                }
                ([], _) => HookOutcome::InfrastructureFailed(HookFailure::ProtocolViolation(
                    "the driver exited 0 without a verdict record",
                )),
                _ => HookOutcome::InfrastructureFailed(HookFailure::ProtocolViolation(
                    "the verdict record is inconsistent with the exit status",
                )),
            },
            _ => HookOutcome::InfrastructureFailed(HookFailure::ProtocolViolation(
                "the verdict record is not exactly one byte followed by EOF",
            )),
        },
    }
}

/// Test seams over the private classifier and drain.
#[cfg(test)]
pub(crate) fn classify_for_test(
    protocol: ResultProtocol,
    status: Option<std::process::ExitStatus>,
    record: Option<Vec<u8>>,
) -> HookOutcome {
    let verdict = record.map(Verdict::Record);
    classify(protocol, status, HookEvidence::default(), verdict)
}

#[cfg(test)]
pub(crate) async fn drain_for_test(stream: &[u8]) -> Option<(Vec<u8>, bool)> {
    drain(Some(stream))
        .await
        .map(|captured| (captured.bytes, captured.truncated))
}
