//! How a run starts a child, in one place (Story 26.7).
//!
//! A daemon of the run and a pane's rustain are started the same way: they die with the
//! launcher, they inherit exactly the descriptors the run names (the public CA, and for a
//! pane the decision port) and no other descriptor of the launcher's. The two callers
//! differ in one thing: a pane's child also gets a session of its own with its terminal as
//! the controlling one.

use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::path::Path;

/// The most descriptors a child may inherit beyond stderr.
const KEEP_MAX: usize = 3;

/// The descriptors a child keeps across `exec`, sorted so the child can close every other
/// range without allocating.
#[derive(Debug, Clone, Copy)]
pub struct Keep {
    fds: [RawFd; KEEP_MAX],
    count: usize,
}

impl Keep {
    /// Keep `fds` (each at least 3).
    ///
    /// # Errors
    /// More than three descriptors, or one that is a standard stream.
    pub fn new(fds: &[RawFd]) -> std::io::Result<Self> {
        if fds.len() > KEEP_MAX || fds.iter().any(|fd| *fd < 3) {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut sorted = [0; KEEP_MAX];
        sorted[..fds.len()].copy_from_slice(fds);
        sorted[..fds.len()].sort_unstable();
        Ok(Self {
            fds: sorted,
            count: fds.len(),
        })
    }

    /// The kept descriptors, ascending.
    #[must_use]
    pub fn fds(&self) -> &[RawFd] {
        &self.fds[..self.count]
    }
}

/// Runs in the forked child, before `exec`: death with the launcher, optionally a session of
/// its own with descriptor 0 as the controlling terminal, the `keep` descriptors made
/// inheritable, and every other descriptor above stderr closed by the `exec`.
///
/// # Errors
/// Any step failed; the child is not started.
pub fn prepare(launcher: libc::pid_t, keep: Keep, terminal: bool) -> std::io::Result<()> {
    // SAFETY: only async-signal-safe calls (`setsid`, `ioctl`, `prctl`, `getppid`, `fcntl`,
    // `syscall`) and no allocation between `fork` and `exec`.
    unsafe {
        if terminal {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // The launcher may have died between `fork` and `prctl`.
        if libc::getppid() != launcher {
            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
        }
        for fd in keep.fds() {
            let flags = libc::fcntl(*fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        let cloexec = libc::c_long::from(libc::CLOSE_RANGE_CLOEXEC);
        let mut start: libc::c_long = 3;
        for fd in keep.fds() {
            let fd = libc::c_long::from(*fd);
            if fd > start && libc::syscall(libc::SYS_close_range, start, fd - 1, cloexec) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            start = start.max(fd + 1);
        }
        if libc::syscall(
            libc::SYS_close_range,
            start,
            libc::c_long::from(u32::MAX),
            cloexec,
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Whether this kernel has what [`prepare`] needs: `close_range` with its close-on-exec flag
/// (Linux 5.11). Asked of the kernel with a call that closes nothing.
#[must_use]
pub fn close_range_supported() -> bool {
    // SAFETY: closing the range of the one number no process can have open, close-on-exec,
    // changes no descriptor; an old kernel answers with an error.
    unsafe {
        libc::syscall(
            libc::SYS_close_range,
            libc::c_long::from(u32::MAX),
            libc::c_long::from(u32::MAX),
            libc::c_long::from(libc::CLOSE_RANGE_CLOEXEC),
        ) == 0
    }
}

/// What a child of a run is doing, as far as its parent can tell without reaping it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildState {
    Running,
    /// Exited and not yet reaped: its number is still reserved.
    Exited,
    /// No such child any more: someone else reaped it, so it is never signalled.
    Gone,
}

/// The state of a child, without reaping it.
#[must_use]
pub fn child_state(pid: u32) -> ChildState {
    // SAFETY: an all-zero `siginfo_t` is a valid out-parameter.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `waitid` with `WNOHANG | WNOWAIT` only inspects the child and writes to
    // `info`, which is valid for writes.
    let status = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // An error (no such child) means it is gone; with `WNOHANG` and no change of state the
    // kernel leaves `si_signo` zero.
    if status != 0 {
        ChildState::Gone
    } else if info.si_signo != 0 {
        ChildState::Exited
    } else {
        ChildState::Running
    }
}

/// Signal the process group a child of this run leads.
pub fn signal_group(pid: u32, signal: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: `kill` with a negative pid signals the group led by a child this run
        // started and has not reaped; the result is ignored because the group may already
        // be gone.
        unsafe {
            libc::kill(-pid, signal);
        }
    }
}

/// Whether this is the process's main thread, which lives as long as the process.
#[must_use]
pub fn on_main_thread() -> bool {
    // SAFETY: `gettid` and `getpid` have no preconditions.
    unsafe { libc::syscall(libc::SYS_gettid) == libc::c_long::from(libc::getpid()) }
}

/// A read-only descriptor of the run's public CA at a number of at least 10, so it cannot
/// land on a number the standard library or the launcher already holds; close-on-exec here
/// and made inheritable only in the child.
///
/// # Errors
/// The CA could not be opened.
pub fn open_ca(ca_path: &Path) -> std::io::Result<OwnedFd> {
    let file = std::fs::File::open(ca_path)?;
    // SAFETY: `fcntl` with `F_DUPFD_CLOEXEC` only reads the descriptor of `file`, which is
    // open for the whole call.
    let raw = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a descriptor `fcntl` just made and nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_kernel_is_asked_for_close_range_without_closing_anything() {
        // The probe is the call `prepare` makes; the test host must have it to run the pack at all.
        assert!(close_range_supported());
        // Nothing was closed: standard streams and this test's own descriptors are open.
        // SAFETY: `fcntl(F_GETFD)` only reads flags.
        assert!(unsafe { libc::fcntl(2, libc::F_GETFD) } >= 0);
    }

    #[test]
    fn kept_descriptors_are_sorted_and_standard_streams_are_refused() {
        let keep = Keep::new(&[63, 11]).expect("two descriptors");
        assert_eq!(keep.fds(), &[11, 63]);
        assert!(Keep::new(&[2]).is_err());
        assert!(Keep::new(&[4, 5, 6, 7]).is_err());
        assert!(Keep::new(&[]).expect("none").fds().is_empty());
    }
}
