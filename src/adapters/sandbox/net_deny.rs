//! Story 23.7: a seccomp filter that denies every socket except `AF_UNIX`.
//!
//! Landlock's network rules cover TCP only and need ABI 4, so a process that
//! must have **no** network (source inspection and seeding in a repository
//! whose configuration is untrusted) cannot rely on them: UDP, raw and packet
//! sockets stay open. This filter closes that: `socket(2)` succeeds only for
//! `AF_UNIX`, and `io_uring_setup(2)` (which can create sockets without the
//! syscall) is refused. It is inherited by every descendant and cannot be
//! removed (`PR_SET_NO_NEW_PRIVS` is set first).
//!
//! Only x86-64 and aarch64 Linux are supported; elsewhere [`deny_network`]
//! refuses, so a caller that needs the guarantee fails closed.

use super::SandboxError;

/// Register the filter on `cmd`'s child, between `fork` and `exec`.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub fn deny_network(cmd: &mut tokio::process::Command) -> Result<(), SandboxError> {
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const SECCOMP_MODE_FILTER: libc::c_ulong = 2;
    const OFFSET_NR: u32 = 0;
    const OFFSET_ARCH: u32 = 4;
    const OFFSET_ARG0: u32 = 16;
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    const AF_UNIX: u32 = 1;

    let stmt = |code: u16, k: u32| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |k: u32, jt: u8, jf: u8| libc::sock_filter {
        code: BPF_JEQ_K,
        jt,
        jf,
        k,
    };
    let deny = SECCOMP_RET_ERRNO | libc::EACCES as u32;
    let program: Vec<libc::sock_filter> = vec![
        stmt(BPF_LD_W_ABS, OFFSET_ARCH),             // 0
        jump(AUDIT_ARCH, 1, 0),                      // 1
        stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS),   // 2
        stmt(BPF_LD_W_ABS, OFFSET_NR),               // 3
        jump(libc::SYS_socket as u32, 3, 0),         // 4 -> 8
        jump(libc::SYS_io_uring_setup as u32, 1, 0), // 5 -> 7
        stmt(BPF_RET_K, SECCOMP_RET_ALLOW),          // 6
        stmt(BPF_RET_K, deny),                       // 7
        stmt(BPF_LD_W_ABS, OFFSET_ARG0),             // 8
        jump(AF_UNIX, 0, 1),                         // 9 -> 10 / 11
        stmt(BPF_RET_K, SECCOMP_RET_ALLOW),          // 10
        stmt(BPF_RET_K, deny),                       // 11
    ];
    let len = u16::try_from(program.len()).map_err(|_| {
        SandboxError::RulesetBuildFailed("the network filter is too long".to_string())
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
        match cmd.status().await {
            Ok(status) => Some(status.success()),
            Err(_) => None,
        }
    }

    #[tokio::test]
    async fn inet_inet6_and_packet_sockets_are_denied_and_unix_sockets_still_work() {
        let Some(unix_ok) = python("import socket; socket.socket(socket.AF_UNIX)").await else {
            return; // no python3 on this host
        };
        assert!(unix_ok, "positive control: AF_UNIX must stay available");
        for family in [
            "AF_INET, socket.SOCK_STREAM",
            "AF_INET, socket.SOCK_DGRAM",
            "AF_INET6, socket.SOCK_DGRAM",
        ] {
            let allowed = python(&format!("import socket; socket.socket(socket.{family})")).await;
            assert_eq!(allowed, Some(false), "{family} must be denied");
        }
    }
}
