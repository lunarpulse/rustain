//! The seccomp filter that complements Landlock for the one-document child
//! (Story 23.12).
//!
//! Landlock (ABI < 9) cannot stop a process from opening UDP, raw or Unix
//! sockets, and only handles TCP from ABI 4. A language server needs none of
//! them, so the filter denies creating, connecting and accepting sockets (a
//! `socketpair` stays: both ends are already inside the process tree), plus the
//! interfaces that reach a socket or another process without a socket
//! (`io_uring`, `ptrace`, cross-process memory access, `pidfd_getfd`) and the
//! ones that would rebuild the namespace (`unshare`, `setns`, `mount`...).
//!
//! The program is built in the parent; the child only issues `prctl`, which
//! allocates nothing and is safe between `fork` and `exec`. Unknown
//! architectures have no filter, so the profile is refused there.

use libc::c_long;

use super::{SandboxAdapterKind, SandboxError};

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;
const PR_SET_SECCOMP: libc::c_int = 22;
const SECCOMP_MODE_FILTER: libc::c_ulong = 2;
/// `struct seccomp_data` offsets.
const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;
/// x32 syscalls share the x86_64 audit arch and set this bit.
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Denied with `EPERM`.
const DENIED: &[c_long] = &[
    libc::SYS_socket,
    libc::SYS_connect,
    libc::SYS_bind,
    libc::SYS_listen,
    libc::SYS_accept,
    libc::SYS_accept4,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_pidfd_getfd,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_keyctl,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_unshare,
    libc::SYS_setns,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
];

/// One classic-BPF instruction (`struct sock_filter`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

/// `struct sock_fprog`.
#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

/// A built filter, ready to install in the forked child.
#[derive(Debug)]
pub(crate) struct DenyFilter(Vec<SockFilter>);

fn insn(code: u16, jt: u8, jf: u8, k: u32) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

impl DenyFilter {
    /// Build the filter, or say why this architecture has none.
    pub(crate) fn build() -> Result<Self, SandboxError> {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let mut tests: Vec<(u16, u32)> = Vec::with_capacity(DENIED.len() + 1);
            #[cfg(target_arch = "x86_64")]
            tests.push((BPF_JGE_K, X32_SYSCALL_BIT));
            #[cfg(not(target_arch = "x86_64"))]
            let _ = BPF_JGE_K;
            for nr in DENIED {
                let nr = u32::try_from(*nr).map_err(|_| unsupported("syscall number"))?;
                tests.push((BPF_JEQ_K, nr));
            }
            let mut program = vec![
                insn(BPF_LD_W_ABS, 0, 0, OFFSET_ARCH),
                insn(BPF_JEQ_K, 1, 0, AUDIT_ARCH),
                insn(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
                insn(BPF_LD_W_ABS, 0, 0, OFFSET_NR),
            ];
            let count = tests.len();
            for (index, (code, k)) in tests.into_iter().enumerate() {
                // Each test jumps over the remaining tests and the ALLOW to the deny.
                let jump = u8::try_from(count - index).map_err(|_| unsupported("filter size"))?;
                program.push(insn(code, jump, 0, k));
            }
            program.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));
            program.push(insn(
                BPF_RET_K,
                0,
                0,
                SECCOMP_RET_ERRNO | libc::EPERM as u32,
            ));
            Ok(Self(program))
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = (
                BPF_JGE_K,
                BPF_JEQ_K,
                BPF_LD_W_ABS,
                OFFSET_NR,
                OFFSET_ARCH,
                insn,
            );
            Err(unsupported("architecture"))
        }
    }

    /// The program's instructions, for tests.
    #[cfg(test)]
    pub(crate) fn instructions(&self) -> &[SockFilter] {
        &self.0
    }

    /// Set no-new-privs and install the filter on the calling thread. Allocates
    /// nothing: call it between `fork` and `exec`.
    pub(crate) fn install(&self) -> std::io::Result<()> {
        let len = u16::try_from(self.0.len())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::E2BIG))?;
        let program = SockFprog {
            len,
            filter: self.0.as_ptr(),
        };
        // SAFETY: PR_SET_NO_NEW_PRIVS takes four integer arguments.
        let set = unsafe {
            libc::prctl(
                PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        if set != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `program` and the instructions it points to outlive the call, which
        // copies the filter into the kernel.
        let set = unsafe {
            libc::prctl(
                PR_SET_SECCOMP,
                SECCOMP_MODE_FILTER,
                std::ptr::from_ref(&program),
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        if set != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

fn unsupported(what: &str) -> SandboxError {
    SandboxError::Unsupported {
        adapter: SandboxAdapterKind::Landlock,
        reason: format!("no seccomp filter for this host ({what})"),
    }
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::*;

    #[test]
    fn every_test_jumps_to_the_final_deny() {
        let filter = DenyFilter::build().expect("filter builds on a supported architecture");
        let program = filter.instructions();
        let deny = program.len() - 1;
        assert_eq!(program[deny].code, BPF_RET_K);
        assert_eq!(program[deny - 1].k, SECCOMP_RET_ALLOW);
        for (index, instruction) in program.iter().enumerate().skip(4) {
            if instruction.code == BPF_JEQ_K || instruction.code == BPF_JGE_K {
                assert_eq!(
                    index + 1 + usize::from(instruction.jt),
                    deny,
                    "test {index}"
                );
            }
        }
    }

    #[test]
    fn the_filter_names_socket_and_io_uring() {
        let filter = DenyFilter::build().unwrap();
        let named = |nr: c_long| filter.instructions().iter().any(|i| i.k == nr as u32);
        assert!(named(libc::SYS_socket));
        assert!(named(libc::SYS_connect));
        assert!(named(libc::SYS_io_uring_setup));
        assert!(!named(libc::SYS_getpid));
    }
}
