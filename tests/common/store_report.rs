//! Failure-only diagnostics for the trusted data root: one line per path from
//! `/` down to the data root and its `usage`/`traces` children, with the facts
//! the record authority's ancestor and data-directory checks consult (owner,
//! mode, and where the platform allows, extended-ACL state, filesystem type and
//! mount point).
//!
//! No file content is read or printed. Callers put the text in an assertion's
//! panic message, so nothing prints on success.

/// One line per path from `/` down to the data root and its `usage`/`traces`
/// children. The platform module is chosen here so a target that never calls
/// this still compiles without an unused re-export.
#[cfg(target_os = "linux")]
pub fn store_report(data_root: &std::path::Path) -> String {
    linux::store_report(data_root)
}

#[cfg(not(target_os = "linux"))]
pub fn store_report(data_root: &std::path::Path) -> String {
    fallback::store_report(data_root)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CString, OsStr};
    use std::fmt::Write as _;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, Path, PathBuf};

    const OPEN_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    #[derive(Clone, Copy, PartialEq)]
    enum Role {
        Ancestor,
        DataRoot,
        Child,
    }

    /// Mount point bookkeeping while walking down from `/`.
    struct Mount {
        point: PathBuf,
        dev: u64,
    }

    /// One line per path from `/` to `data_root`, then its `usage` and `traces`
    /// children. `data_root` is resolved lexically (no link is followed).
    pub fn store_report(data_root: &Path) -> String {
        let absolute = std::path::absolute(data_root).unwrap_or_else(|_| data_root.to_path_buf());
        let mut out = format!(
            "store report for {} (euid {})\n",
            data_root.display(),
            // SAFETY: geteuid has no preconditions.
            unsafe { libc::geteuid() }
        );
        // SAFETY: the literal is NUL-terminated and the flags request a read-only directory.
        let root_raw = unsafe {
            libc::open(
                c"/".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if root_raw < 0 {
            let _ = writeln!(out, "/: open failed: {}", std::io::Error::last_os_error());
            return out;
        }
        // SAFETY: `root_raw` is a freshly opened descriptor owned by nobody else.
        let mut dir = unsafe { OwnedFd::from_raw_fd(root_raw) };
        let mut mount = Mount {
            point: PathBuf::from("/"),
            dev: 0,
        };
        let mut path = PathBuf::from("/");
        let names: Vec<&OsStr> = absolute
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                Component::ParentDir => Some(OsStr::new("..")),
                _ => None,
            })
            .collect();
        let last = names.len();
        match line(
            &mut out,
            &path,
            dir.as_raw_fd(),
            OsStr::new("."),
            &mut mount,
            role(0, last),
        ) {
            Some(next) => dir = next,
            None => return out,
        }
        for (index, name) in names.iter().enumerate() {
            path.push(name);
            match line(
                &mut out,
                &path,
                dir.as_raw_fd(),
                name,
                &mut mount,
                role(index + 1, last),
            ) {
                Some(next) => dir = next,
                None => return out,
            }
        }
        for child in ["usage", "traces"] {
            let child_path = path.join(child);
            line(
                &mut out,
                &child_path,
                dir.as_raw_fd(),
                OsStr::new(child),
                &mut mount,
                Role::Child,
            );
        }
        out
    }

    fn role(depth: usize, last: usize) -> Role {
        if depth == last {
            Role::DataRoot
        } else {
            Role::Ancestor
        }
    }

    /// Appends the report line for `name` inside `parent`; returns the opened
    /// directory when it is one that can be descended into.
    #[allow(clippy::unnecessary_cast)]
    fn line(
        out: &mut String,
        path: &Path,
        parent: RawFd,
        name: &OsStr,
        mount: &mut Mount,
        role: Role,
    ) -> Option<OwnedFd> {
        let Ok(c_name) = CString::new(name.as_bytes()) else {
            let _ = writeln!(out, "{}: name has a NUL byte", path.display());
            return None;
        };
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `c_name` is NUL-terminated and `st` is a valid out-pointer.
        let rc = unsafe {
            libc::fstatat(
                parent,
                c_name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if role == Role::Child && error.raw_os_error() == Some(libc::ENOENT) {
                let _ = writeln!(out, "{}: absent", path.display());
            } else {
                let _ = writeln!(out, "{}: fstatat failed: {error}", path.display());
            }
            return None;
        }
        // SAFETY: fstatat succeeded and initialised `st`.
        let st = unsafe { st.assume_init() };
        let kind_bits = st.st_mode as u32 & libc::S_IFMT as u32;
        let kind = match kind_bits {
            x if x == libc::S_IFDIR as u32 => "dir",
            x if x == libc::S_IFREG as u32 => "file",
            x if x == libc::S_IFLNK as u32 => "symlink",
            _ => "other",
        };
        let mode = st.st_mode as u32 & 0o7777;
        let (uid, gid, dev) = (st.st_uid, st.st_gid, st.st_dev as u64);
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let owner_ok = uid == euid || (uid == 0 && role == Role::Ancestor);
        let sealed = if role == Role::Ancestor {
            mode & 0o022 == 0 || mode & 0o1000 != 0
        } else {
            mode & 0o7022 == 0
        };
        if mount.dev != dev {
            mount.dev = dev;
            mount.point = path.to_path_buf();
        }
        let canonical = std::fs::canonicalize(path)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|e| format!("unresolved ({e})"));
        let _ = write!(
            out,
            "{}: canonical={canonical} type={kind} uid={uid} gid={gid} euid={euid} mode={mode:04o} \
             owner_ok={owner_ok} sealed={sealed} dev={dev:#x}",
            path.display()
        );

        let fd = match kind_bits {
            x if x == libc::S_IFDIR as u32 => {
                open_at(parent, &c_name, OPEN_FLAGS | libc::O_DIRECTORY)
            }
            x if x == libc::S_IFREG as u32 => {
                open_at(parent, &c_name, OPEN_FLAGS | libc::O_NONBLOCK)
            }
            _ => Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
        };
        match &fd {
            Ok(fd) => {
                let _ = write!(
                    out,
                    " {} acl: {}",
                    fs_description(fd.as_raw_fd(), mount),
                    acl_state(fd.as_raw_fd())
                );
            }
            Err(error)
                if kind_bits == libc::S_IFDIR as u32 || kind_bits == libc::S_IFREG as u32 =>
            {
                let _ = write!(out, " open failed: {error}");
            }
            Err(_) => {
                let _ = write!(out, " not opened");
            }
        }
        let _ = writeln!(out);
        if kind_bits == libc::S_IFDIR as u32 {
            fd.ok()
        } else {
            None
        }
    }

    fn open_at(parent: RawFd, name: &CString, flags: libc::c_int) -> std::io::Result<OwnedFd> {
        // SAFETY: `name` is NUL-terminated and `parent` is a live descriptor.
        let raw = unsafe { libc::openat(parent, name.as_ptr(), flags) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw` is a freshly opened descriptor owned by nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    fn fs_description(fd: RawFd, mount: &Mount) -> String {
        let mut buf = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `buf` is a valid out-pointer and `fd` is a live descriptor.
        if unsafe { libc::fstatfs(fd, buf.as_mut_ptr()) } != 0 {
            return format!("fs=statfs failed: {}", std::io::Error::last_os_error());
        }
        // SAFETY: fstatfs succeeded and initialised `buf`.
        let magic = unsafe { buf.assume_init() }.f_type as u64 & 0xFFFF_FFFF;
        let name = match magic {
            0xEF53 => "ext4".to_owned(),
            0x0102_1994 => "tmpfs".to_owned(),
            0x858458F6 => "ramfs".to_owned(),
            0x794c_7630 => "overlayfs".to_owned(),
            0x9123_683E => "btrfs".to_owned(),
            0x5846_5342 => "xfs".to_owned(),
            0x1A => "apfs".to_owned(),
            other => format!("{other:#x}"),
        };
        format!("fs={name} mount={}", mount.point.display())
    }

    fn acl_state(fd: RawFd) -> String {
        let probe = |name: &std::ffi::CStr| {
            // SAFETY: `name` is NUL-terminated; a null buffer with size 0 only asks for the size.
            let size = unsafe { libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0) };
            if size >= 0 {
                format!("size {size}")
            } else {
                let error = std::io::Error::last_os_error();
                format!("errno {} ({error})", error.raw_os_error().unwrap_or(0))
            }
        };
        format!(
            "access[{}] default[{}]",
            probe(c"system.posix_acl_access"),
            probe(c"system.posix_acl_default")
        )
    }
}

#[cfg(not(target_os = "linux"))]
mod fallback {
    use std::fmt::Write as _;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Component, Path, PathBuf};

    /// `std`-only facts for `/` and each successive prefix of `data_root`, then its
    /// `usage` and `traces` children; ACL and filesystem state are not reported.
    pub fn store_report(data_root: &Path) -> String {
        let absolute = std::path::absolute(data_root).unwrap_or_else(|_| data_root.to_path_buf());
        let mut out = format!(
            "store report for {} (euid unreported)\n",
            data_root.display()
        );
        let mut path = PathBuf::from("/");
        let mut paths = vec![path.clone()];
        for component in absolute.components() {
            if let Component::Normal(name) = component {
                path.push(name);
                paths.push(path.clone());
            }
        }
        paths.push(path.join("usage"));
        paths.push(path.join("traces"));
        for path in &paths {
            let _ = match std::fs::symlink_metadata(path) {
                Ok(meta) => {
                    let canonical = std::fs::canonicalize(path)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|e| format!("unresolved ({e})"));
                    let kind = if meta.is_dir() {
                        "dir"
                    } else if meta.is_file() {
                        "file"
                    } else if meta.file_type().is_symlink() {
                        "symlink"
                    } else {
                        "other"
                    };
                    writeln!(
                        out,
                        "{}: canonical={canonical} type={kind} uid={} gid={} mode={:04o}",
                        path.display(),
                        meta.uid(),
                        meta.gid(),
                        meta.mode() & 0o7777
                    )
                }
                Err(e) => writeln!(out, "{}: symlink_metadata failed: {e}", path.display()),
            };
        }
        out.push_str("acl=unreported fs=unreported (non-Linux)\n");
        out
    }
}
