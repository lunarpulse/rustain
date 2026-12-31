//! Story 23.7: the seccomp filter of a confined Git that needs nothing from the
//! host but files.
//!
//! * **No sockets at all.** `socket(2)` fails with `EACCES` for **every**
//!   family, `AF_UNIX` included (a repository-selected helper could otherwise
//!   connect to any user service reachable through a socket pathname), and so
//!   does `io_uring_setup(2)`, which can create sockets without the syscall.
//!   Landlock's own network rules cover TCP only (ABI 4+) and are not relied on.
//! * **No metadata changes.** `chmod`/`chown`/`utime*`/`*xattr` (and the
//!   `*xattrat` family) report success without doing anything, so a repository
//!   filter can neither change host permissions or ownership nor plant
//!   attributes, while a Git that merely tidies its own files carries on.
//!
//! The filter is inherited by every descendant and cannot be removed
//! (`PR_SET_NO_NEW_PRIVS` is set first). Only x86-64 and aarch64 Linux are
//! supported; elsewhere [`deny_network`] refuses, so a caller that needs the
//! guarantee fails closed.

use crate::domain::models::sandbox::SandboxError;

/// Syscalls that fail with `EACCES`.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn denied_syscalls(detach: bool) -> Vec<u32> {
    let mut calls = vec![libc::SYS_socket as u32, libc::SYS_io_uring_setup as u32];
    if detach {
        // A delegated command's descendants stay in the command's own process group and
        // session, where the host can reap them: no `setsid`, no `setpgid`.
        calls.push(libc::SYS_setsid as u32);
        calls.push(libc::SYS_setpgid as u32);
    }
    calls
}

/// Syscalls that return success without running (`errno` 0).
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn neutralized_syscalls() -> Vec<u32> {
    let mut calls = vec![
        libc::SYS_fchmod as u32,
        libc::SYS_fchmodat as u32,
        libc::SYS_fchown as u32,
        libc::SYS_fchownat as u32,
        libc::SYS_utimensat as u32,
        libc::SYS_setxattr as u32,
        libc::SYS_lsetxattr as u32,
        libc::SYS_fsetxattr as u32,
        libc::SYS_removexattr as u32,
        libc::SYS_lremovexattr as u32,
        libc::SYS_fremovexattr as u32,
        452, // fchmodat2
        463, // setxattrat
        466, // removexattrat
    ];
    #[cfg(target_arch = "x86_64")]
    calls.extend([
        libc::SYS_chmod as u32,
        libc::SYS_chown as u32,
        libc::SYS_lchown as u32,
        libc::SYS_utime as u32,
        libc::SYS_utimes as u32,
        libc::SYS_futimesat as u32,
    ]);
    calls
}

/// The classic-BPF program: arch check, then a jump per listed syscall.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn program(detach: bool) -> Vec<libc::sock_filter> {
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    #[cfg(target_arch = "x86_64")]
    const BPF_JSET_K: u16 = 0x45;
    #[cfg(target_arch = "x86_64")]
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;

    let stmt = |code: u16, k: u32| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let denied = denied_syscalls(detach);
    let neutralized = neutralized_syscalls();
    let entries = denied.len() + neutralized.len();
    // Layout: 0 ld arch, 1 jeq arch, 2 kill, 3 ld nr, [x86-64 only: 4 jset x32 bit, 5 kill],
    // then the jumps, then allow, deny, neutralize.
    #[cfg(target_arch = "x86_64")]
    let first = 6;
    #[cfg(not(target_arch = "x86_64"))]
    let first = 4;
    let allow_at = first + entries;
    let deny_at = allow_at + 1;
    let neutral_at = allow_at + 2;
    let mut out = vec![
        stmt(BPF_LD_W_ABS, 4),
        libc::sock_filter {
            code: BPF_JEQ_K,
            jt: 1,
            jf: 0,
            k: AUDIT_ARCH,
        },
        stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS),
        stmt(BPF_LD_W_ABS, 0),
    ];
    // The x32 ABI shares the x86-64 audit architecture but numbers its calls `nr | 0x4000_0000`:
    // none of the native numbers below match, so it would fall through to allow. No x32 call
    // is ever allowed.
    #[cfg(target_arch = "x86_64")]
    {
        out.push(libc::sock_filter {
            code: BPF_JSET_K,
            jt: 0,
            jf: 1,
            k: X32_SYSCALL_BIT,
        });
        out.push(stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS));
    }
    for (index, (nr, target)) in denied
        .iter()
        .map(|nr| (*nr, deny_at))
        .chain(neutralized.iter().map(|nr| (*nr, neutral_at)))
        .enumerate()
    {
        out.push(libc::sock_filter {
            code: BPF_JEQ_K,
            jt: u8::try_from(target - (first + index) - 1).unwrap_or(u8::MAX),
            jf: 0,
            k: nr,
        });
    }
    out.push(stmt(BPF_RET_K, SECCOMP_RET_ALLOW));
    out.push(stmt(BPF_RET_K, SECCOMP_RET_ERRNO | libc::EACCES as u32));
    out.push(stmt(BPF_RET_K, SECCOMP_RET_ERRNO));
    out
}

/// Register the filter on `cmd`'s child, between `fork` and `exec`.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub fn deny_network(cmd: &mut tokio::process::Command) -> Result<(), SandboxError> {
    install(cmd, false)
}

/// [`deny_network`], and the command's descendants also cannot leave its process group or
/// session (`setsid`, `setpgid` fail), so killing the group reaches all of them.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub fn deny_network_and_detach(cmd: &mut tokio::process::Command) -> Result<(), SandboxError> {
    install(cmd, true)
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn install(cmd: &mut tokio::process::Command, detach: bool) -> Result<(), SandboxError> {
    const SECCOMP_MODE_FILTER: libc::c_ulong = 2;

    let program = program(detach);
    let len = u16::try_from(program.len()).map_err(|_| {
        SandboxError::RulesetBuildFailed("the confinement filter is too long".to_string())
    })?;
    // SAFETY: the closure runs after fork, before exec. It only issues two
    // prctl calls on data owned by the closure (no allocation, no locks); the
    // filter program outlives the call because the closure owns it.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let fprog = libc::sock_fprog {
                len,
                filter: program.as_ptr() as *mut libc::sock_filter,
            };
            if libc::prctl(
                libc::PR_SET_SECCOMP,
                SECCOMP_MODE_FILTER,
                &fprog as *const libc::sock_fprog,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub fn deny_network_and_detach(cmd: &mut tokio::process::Command) -> Result<(), SandboxError> {
    deny_network(cmd)
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub fn deny_network(_cmd: &mut tokio::process::Command) -> Result<(), SandboxError> {
    Err(SandboxError::Unsupported {
        adapter: super::SandboxAdapterKind::NoOp,
        reason: "no seccomp network filter exists for this platform".to_string(),
    })
}

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests {
    use super::*;

    async fn python(code: &str) -> Option<bool> {
        let mut cmd = tokio::process::Command::new("python3");
        cmd.arg("-c").arg(code);
        deny_network(&mut cmd).unwrap();
        cmd.status().await.ok().map(|status| status.success())
    }

    #[tokio::test]
    async fn every_socket_family_is_denied_including_unix() {
        let Some(control) = python("print(1)").await else {
            return; // no python3 on this host
        };
        assert!(control, "positive control: the confined interpreter runs");
        for family in [
            "AF_UNIX, socket.SOCK_STREAM",
            "AF_INET, socket.SOCK_STREAM",
            "AF_INET, socket.SOCK_DGRAM",
            "AF_INET6, socket.SOCK_DGRAM",
        ] {
            let allowed = python(&format!("import socket; socket.socket(socket.{family})")).await;
            assert_eq!(allowed, Some(false), "{family} must be denied");
        }
    }

    #[tokio::test]
    async fn metadata_mutation_reports_success_but_changes_nothing() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let code = format!(
            "import os; p={:?}; os.chmod(p, 0o600); os.utime(p, (0, 0)); print(1)",
            file.display().to_string()
        );
        let Some(ran) = python(&code).await else {
            return;
        };
        assert!(ran, "the neutralized calls must not fail");
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o644,
            "chmod was a no-op"
        );
        assert_ne!(meta.mtime(), 0, "utime was a no-op");
    }

    /// An x32-numbered call carries the x86-64 audit architecture; the filter kills it instead
    /// of letting it fall through to allow (a native-number-only filter would let `setsid`
    /// through under the x32 number). Without the filter the call is merely unknown.
    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn an_x32_numbered_call_is_killed_not_allowed() {
        use std::os::unix::process::ExitStatusExt as _;
        let mut cmd = tokio::process::Command::new("true");
        deny_network_and_detach(&mut cmd).unwrap();
        // SAFETY: runs after the filter is installed, in the child, before exec; one raw
        // syscall, no allocation.
        unsafe {
            cmd.pre_exec(|| {
                libc::syscall(0x4000_0000 | libc::SYS_setsid, 0, 0, 0);
                Ok(())
            });
        }
        let status = cmd.status().await.unwrap();
        assert_eq!(status.signal(), Some(libc::SIGSYS), "{status:?}");
    }

    #[test]
    fn every_jump_stays_inside_the_filter() {
        let program = program(false);
        for (index, insn) in program.iter().enumerate() {
            if insn.code == 0x15 && index >= 4 {
                assert!(index + 1 + usize::from(insn.jt) < program.len());
            }
        }
    }
}
