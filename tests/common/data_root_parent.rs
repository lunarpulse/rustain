//! Parent directory for the trusted data root of the 23.8 trace fixtures.
//!
//! The record authority refuses a data root whose ancestors carry an ACL, are
//! writable by others or are owned by a third party, and the session store
//! refuses a data root inside a writable root (workspace, `/tmp`, `$TMPDIR`,
//! `/dev/shm`, `~/.cache`, `~/.npm`). Hosted runners differ in whether `$HOME`
//! satisfies the first rule, so the fixtures choose the parent here instead of
//! assuming it.
//!
//! Selection: `RUSTAIN_TEST_DATA_PARENT` (canonicalized, must be an existing
//! directory) wins. Otherwise on Linux the first acceptable of `$HOME`, then
//! `/var/tmp`; elsewhere `$HOME`. Nothing falls back to a rejected candidate:
//! when none is acceptable the panic names each candidate and its reason.
//! A Linux candidate is accepted when, walking from `/` with no-follow
//! directory opens, every component is a directory owned by uid 0 or the
//! effective uid, none is group/other-writable unless sticky, none has a
//! `system.posix_acl_access` or `system.posix_acl_default` xattr (`ENODATA` is
//! none; `EOPNOTSUPP` is none only on tmpfs/ramfs; any other errno rejects),
//! the candidate sits on a filesystem the session store supports (ext, XFS,
//! btrfs, tmpfs, ZFS), and a `0700` directory can be created and removed
//! inside it.

use std::path::PathBuf;

/// See the module documentation.
pub fn data_root_parent() -> PathBuf {
    if let Some(value) = std::env::var_os("RUSTAIN_TEST_DATA_PARENT")
        && !value.is_empty()
    {
        let path = PathBuf::from(&value);
        let canonical = std::fs::canonicalize(&path)
            .unwrap_or_else(|e| panic!("RUSTAIN_TEST_DATA_PARENT {path:?} is not accessible: {e}"));
        assert!(
            canonical.is_dir(),
            "RUSTAIN_TEST_DATA_PARENT {path:?} must be a directory"
        );
        return canonical;
    }
    select()
}

#[cfg(not(target_os = "linux"))]
fn select() -> PathBuf {
    std::fs::canonicalize(env!("HOME"))
        .unwrap_or_else(|e| panic!("HOME {:?} is not accessible: {e}", env!("HOME")))
}

#[cfg(target_os = "linux")]
fn select() -> PathBuf {
    let candidates = [PathBuf::from(env!("HOME")), PathBuf::from("/var/tmp")];
    let mut rejections = Vec::new();
    for candidate in &candidates {
        match linux::check(candidate) {
            Ok(canonical) => return canonical,
            Err(reason) => rejections.push(format!("{}: {reason}", candidate.display())),
        }
    }
    panic!(
        "no acceptable data-root parent (set RUSTAIN_TEST_DATA_PARENT to override):\n{}",
        rejections.join("\n")
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::{Component, Path, PathBuf};

    const OPEN_FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC;
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    const ACL_NAMES: [&[u8]; 2] = [b"system.posix_acl_access\0", b"system.posix_acl_default\0"];
    /// The filesystems the trusted session store accepts for protected storage
    /// (`verify_local_filesystem` in `src/infrastructure/session_store.rs`).
    const SUPPORTED_MAGIC: [i64; 5] = [0xef53, 0x5846_5342, 0x9123_683e, 0x0102_1994, 0x2fc1_2fc1];

    pub fn check(candidate: &Path) -> Result<PathBuf, String> {
        let canonical =
            std::fs::canonicalize(candidate).map_err(|e| format!("cannot canonicalize: {e}"))?;
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let mut current = open_root()?;
        inspect(&current, Path::new("/"), euid)?;
        let mut walked = PathBuf::from("/");
        for component in canonical.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            walked.push(name);
            let name = CString::new(name.as_bytes())
                .map_err(|_| format!("{} contains a NUL byte", walked.display()))?;
            // SAFETY: `current` is a live directory fd and `name` is NUL-terminated.
            let fd = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), OPEN_FLAGS) };
            if fd < 0 {
                return Err(format!(
                    "{}: not an openable directory without following links: {}",
                    walked.display(),
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: `fd` was just returned by openat and is owned here.
            current = unsafe { OwnedFd::from_raw_fd(fd) };
            inspect(&current, &walked, euid)?;
        }
        verify_filesystem(&current, &canonical)?;
        prove_writable(&canonical)?;
        Ok(canonical)
    }

    fn open_root() -> Result<OwnedFd, String> {
        // SAFETY: the path literal is NUL-terminated.
        let fd = unsafe { libc::open(c"/".as_ptr(), OPEN_FLAGS) };
        if fd < 0 {
            return Err(format!(
                "cannot open /: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `fd` was just returned by open and is owned here.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn inspect(fd: &OwnedFd, path: &Path, euid: u32) -> Result<(), String> {
        let raw: RawFd = fd.as_raw_fd();
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `raw` is a live fd and `st` is valid for writes.
        if unsafe { libc::fstat(raw, st.as_mut_ptr()) } != 0 {
            return Err(format!(
                "{}: fstat failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: fstat succeeded and initialized the struct.
        let st = unsafe { st.assume_init() };
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(format!("{} is not a directory", path.display()));
        }
        if st.st_uid != 0 && st.st_uid != euid {
            return Err(format!(
                "{} is owned by uid {} (need 0 or {euid})",
                path.display(),
                st.st_uid
            ));
        }
        if st.st_mode & 0o022 != 0 && st.st_mode & libc::S_ISVTX == 0 {
            return Err(format!(
                "{} is group/other-writable without the sticky bit (mode {:o})",
                path.display(),
                st.st_mode & 0o7777
            ));
        }
        for name in ACL_NAMES {
            // SAFETY: `name` is NUL-terminated; a null buffer with size 0 queries the size.
            let n = unsafe { libc::fgetxattr(raw, name.as_ptr().cast(), std::ptr::null_mut(), 0) };
            if n >= 0 {
                return Err(format!(
                    "{} carries {} ({n} bytes)",
                    path.display(),
                    String::from_utf8_lossy(&name[..name.len() - 1])
                ));
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENODATA) => {}
                Some(libc::EOPNOTSUPP) if is_tmpfs_or_ramfs(raw) => {}
                Some(code) => {
                    return Err(format!(
                        "{}: cannot read {} (errno {code}: {err})",
                        path.display(),
                        String::from_utf8_lossy(&name[..name.len() - 1])
                    ));
                }
                None => {
                    return Err(format!("{}: xattr probe failed: {err}", path.display()));
                }
            }
        }
        Ok(())
    }

    fn is_tmpfs_or_ramfs(raw: RawFd) -> bool {
        let mut fs = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `raw` is a live fd and `fs` is valid for writes.
        if unsafe { libc::fstatfs(raw, fs.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: fstatfs succeeded and initialized the struct.
        let magic = unsafe { fs.assume_init() }.f_type;
        magic == TMPFS_MAGIC || magic == RAMFS_MAGIC
    }

    fn verify_filesystem(fd: &OwnedFd, path: &Path) -> Result<(), String> {
        let mut fs = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `fd` is a live fd and `fs` is valid for writes.
        if unsafe { libc::fstatfs(fd.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
            return Err(format!(
                "{}: fstatfs failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: fstatfs succeeded and initialized the struct.
        let kind = unsafe { fs.assume_init() }.f_type;
        if SUPPORTED_MAGIC.contains(&kind) {
            return Ok(());
        }
        Err(format!(
            "{}: filesystem type {kind:#x} is not one the session store supports",
            path.display()
        ))
    }

    fn prove_writable(dir: &Path) -> Result<(), String> {
        // Tests run in parallel inside one process, so the probe name is unique per call.
        static PROBES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let serial = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let probe = dir.join(format!(".rustain-probe-{}-{serial}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&probe)
            .map_err(|e| format!("cannot create a directory inside {}: {e}", dir.display()))?;
        std::fs::remove_dir(&probe)
            .map_err(|e| format!("cannot remove probe {}: {e}", probe.display()))
    }
}

/// A private directory for `XDG_RUNTIME_DIR` of a daemon that runs with
/// `RUSTAIN_LOCAL_SESSIONS=1`: under the same acceptable parent as the data roots, never under
/// a root a tool command may write (`/tmp`, the workspace), which the daemon refuses.
#[allow(dead_code)]
pub fn registry_root(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(data_root_parent())
        .expect("registry root under the home")
}
