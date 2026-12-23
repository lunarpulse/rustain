//! The confined process of one external ACP peer (Story 24.5, ADR-24-5-01 decision 2).
//!
//! The registered executable runs with an empty environment plus the literal entries of its
//! own registration, only stdin and stdout (every other inherited descriptor is closed at
//! exec), no stderr, a private scratch directory as its working directory and its own process
//! group, under the strict external-agent sandbox profile. The sandbox is applied before
//! `spawn`: when it cannot confine the child nothing runs, YOLO included. The caller owns the
//! returned [`PeerProcess`]; dropping it kills the whole group, and [`PeerProcess::stop`]
//! kills, reaps and proves the group gone within a finite bound.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use super::registry::AgentProfile;
use crate::domain::models::sandbox::{DocumentGrant, ExternalAgentProfile};
use crate::domain::ports::SandboxManager;

/// Why no peer was started. Nothing has run in any of these cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchError {
    /// The executable is no longer the object (and content) the registration validated.
    ExecutableChanged,
    /// The private scratch directory could not be made.
    Scratch,
    /// The sandbox cannot give the strict profile on this host, or did not enforce it.
    ConfinementUnavailable,
    /// The operating system refused the spawn for another reason.
    Spawn,
    /// The attempt was cancelled, out of time or no longer authorized once setup was done.
    NotAdmittedAtSpawn,
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ExecutableChanged => "the registered executable changed since it was validated",
            Self::Scratch => "a private scratch directory could not be made",
            Self::ConfinementUnavailable => {
                "no enforcing sandbox can confine the external agent on this host"
            }
            Self::Spawn => "the external agent could not be started",
            Self::NotAdmittedAtSpawn => "the attempt ended before the external agent was started",
        })
    }
}

/// Whether the group the peer leads still has a member.
fn group_present(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence; `pgid` is a process group this module led.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The peer and every descendant, owned. Dropping it kills the group.
pub struct PeerProcess {
    child: Option<Child>,
    pgid: i32,
    scratch: Option<tempfile::TempDir>,
}

impl PeerProcess {
    /// The leader's process id (also the group's).
    pub fn pid(&self) -> u32 {
        u32::try_from(self.pgid).unwrap_or(0)
    }

    fn kill_group(&self) {
        // SAFETY: `pgid` is the process group this peer was started as the leader of.
        unsafe {
            libc::killpg(self.pgid, libc::SIGKILL);
        }
    }

    /// Kill the whole group, reap the leader and prove no member remains, all within
    /// `bound`. `Err` means containment could not be proved: the caller reports failure.
    pub async fn stop(mut self, bound: Duration) -> Result<(), StopFailure> {
        self.kill_group();
        let deadline = tokio::time::Instant::now() + bound;
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if tokio::time::timeout_at(deadline, child.wait())
                .await
                .is_err()
            {
                return Err(StopFailure);
            }
        }
        while group_present(self.pgid) {
            if tokio::time::Instant::now() >= deadline {
                return Err(StopFailure);
            }
            // A descendant that is still being torn down: ask again.
            self.kill_group();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(self.scratch.take());
        Ok(())
    }

    /// Whether the leader has exited (an end of file on its stdout is the other signal).
    pub fn try_exit(&mut self) -> Option<std::process::ExitStatus> {
        self.child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten())
    }
}

impl Drop for PeerProcess {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.kill_group();
        }
    }
}

/// Containment of the peer's group could not be proved within the teardown bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopFailure;

/// Fixture-only fault seams of one launch (a unit without the feature).
#[derive(Clone, Copy, Default)]
pub struct LaunchFault {
    /// Make the pre-exec restriction step fail, as an unenforceable sandbox would.
    #[cfg(feature = "test-acp-fixture")]
    pub fail_preexec: bool,
}

/// A started peer: the process and its two pipes, and the confinement that was prepared and
/// (the spawn having succeeded, so every pre-exec restriction having been installed) enforced.
pub struct StartedPeer {
    pub confinement: ExternalAgentProfile,
    pub process: PeerProcess,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

struct Prepared {
    scratch: tempfile::TempDir,
    profile: ExternalAgentProfile,
}

fn grant(object: &crate::adapters::trusted_fs::TrustedObject) -> DocumentGrant {
    DocumentGrant {
        path: object.path.clone(),
        dev: object.dev,
        ino: object.ino,
    }
}

/// The blocking part of startup: the private directory, grant identities and the executable
/// pin. The program is exec'd by path, so its identity and content are re-verified now.
fn prepare(profile: &AgentProfile, scratch_base: &Path) -> Result<Prepared, LaunchError> {
    let pinned = profile.command.digest;
    let verified = crate::adapters::trusted_fs::executable_digest(&profile.command).ok();
    if pinned.is_none() || verified != pinned {
        return Err(LaunchError::ExecutableChanged);
    }
    std::fs::create_dir_all(scratch_base).map_err(|_| LaunchError::Scratch)?;
    let scratch = tempfile::Builder::new()
        .prefix("rustain-acp-")
        .tempdir_in(scratch_base)
        .map_err(|_| LaunchError::Scratch)?;
    let canonical = std::fs::canonicalize(scratch.path()).map_err(|_| LaunchError::Scratch)?;
    let meta = std::fs::metadata(&canonical).map_err(|_| LaunchError::Scratch)?;
    let mut read_paths = Vec::with_capacity(profile.read_paths.len() + 1);
    read_paths.push(grant(&profile.command));
    read_paths.extend(profile.read_paths.iter().map(grant));
    Ok(Prepared {
        scratch,
        profile: ExternalAgentProfile {
            read_paths,
            scratch: DocumentGrant {
                path: canonical,
                dev: meta.dev(),
                ino: meta.ino(),
            },
        },
    })
}

/// Start the peer of `profile` under `sandbox`, or start nothing.
///
/// `still_admitted` is awaited immediately before the spawn, after every setup step: a
/// cancellation, deadline or revocation that happened during setup starts nothing.
pub async fn launch<F, Fut>(
    sandbox: &dyn SandboxManager,
    profile: &AgentProfile,
    scratch_base: &Path,
    fault: LaunchFault,
    still_admitted: F,
) -> Result<StartedPeer, LaunchError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let prepared = {
        let (profile, base) = (profile.clone(), scratch_base.to_path_buf());
        tokio::task::spawn_blocking(move || prepare(&profile, &base))
            .await
            .map_err(|_| LaunchError::Scratch)??
    };
    let Prepared {
        scratch,
        profile: sandbox_profile,
    } = prepared;
    let mut command = Command::new(&profile.command.path);
    command
        .args(&profile.args)
        .env_clear()
        .envs(profile.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(&sandbox_profile.scratch.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    // SAFETY: runs after fork, before exec, and only issues one syscall. CLOSE_RANGE_CLOEXEC
    // marks every descriptor above stderr close-on-exec (leaving Rust's exec-error pipe usable
    // until exec), so no file or socket Rustain inherited from its launcher survives into the
    // peer; the sandbox's own pre-exec hooks run after this one.
    unsafe {
        command.pre_exec(|| {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 4u32) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // A hard-killed host does not leave the peer running (the signal follows the
            // thread that spawned it, so this is a best effort beyond a clean shutdown).
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0,
                0,
                0,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(feature = "test-acp-fixture")]
    if fault.fail_preexec {
        // SAFETY: the hook only returns an error.
        unsafe {
            command.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EPERM)));
        }
    }
    #[cfg(not(feature = "test-acp-fixture"))]
    let _ = fault;
    // Nothing has run yet: a sandbox that cannot give this profile ends the launch here.
    sandbox
        .apply_external_agent(&mut command, &sandbox_profile)
        .await
        .map_err(|_| LaunchError::ConfinementUnavailable)?;
    let admitted = still_admitted().await;
    if !admitted {
        return Err(LaunchError::NotAdmittedAtSpawn);
    }
    let mut child = command.spawn().map_err(|error| {
        // The pre-exec hook reports a restriction that was not fully enforced as EPERM.
        if error.raw_os_error() == Some(libc::EPERM) {
            LaunchError::ConfinementUnavailable
        } else {
            LaunchError::Spawn
        }
    })?;
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or(LaunchError::Spawn)?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let process = PeerProcess {
            child: Some(child),
            pgid,
            scratch: Some(scratch),
        };
        drop(process);
        return Err(LaunchError::Spawn);
    };
    Ok(StartedPeer {
        confinement: sandbox_profile,
        process: PeerProcess {
            child: Some(child),
            pgid,
            scratch: Some(scratch),
        },
        stdin,
        stdout,
    })
}
