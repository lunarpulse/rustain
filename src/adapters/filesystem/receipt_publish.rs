//! Publishing one finished file without replacing anything (Story 24.4, ADR-24-4-01).
//!
//! The destination directory is opened once and held; everything after that is relative to the
//! held descriptor. The file is written into an **unnamed** `O_TMPFILE` inode of that directory,
//! so no staging name exists that another writer could swap, and it is given its final name by
//! `linkat` of the very descriptor that was written and synced (through `/proc/self/fd`, with
//! `AT_SYMLINK_FOLLOW`). `linkat` never replaces an existing entry, so an existing file or
//! symlink is never touched, and the destination never holds a partial file. After the link the
//! entry is compared with the descriptor by device and inode. A name that is not provably the
//! written file is **left untouched** and reported (`LostControl`): this code never deletes a
//! name it cannot prove is its own, and the unnamed inode needs no path cleanup.
//!
//! A filesystem without `O_TMPFILE` is refused: there is no name-based fallback. The
//! implementation is Linux-only (`O_TMPFILE`, `/proc/self/fd`); other hosts refuse the export
//! with a clear error and verification is unaffected.
//!
//! The held directory is compared, by device and inode, with the protected session-store
//! namespace before the file is created and again just before it is linked. The comparison fails
//! **closed**: a destination whose relationship to the namespace cannot be determined is refused.
//! Two checks are made: the ancestry of the held directory up to the filesystem root (catches a
//! path, a symlink or a procfs view that leads below the namespace), and an identity scan of
//! every directory of the namespace (catches a bind mount or any other second view of one). The
//! last check before the link scans first and walks the ancestry last, so a directory moved into
//! an already scanned part of the namespace during the scan is still caught.

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("the output path must name a new file inside an existing directory")]
    BadPath,
    #[error("the output already exists; nothing was replaced")]
    Exists,
    #[error("the output directory is the protected session store (or a view of it)")]
    ProtectedStore,
    #[error(
        "whether the output directory is inside the protected session store cannot be determined, so nothing was written"
    )]
    ProtectionUndetermined,
    #[error(
        "the output directory's filesystem cannot make an unnamed file (O_TMPFILE); nothing was written"
    )]
    Unsupported,
    #[error("exporting a receipt is only supported on Linux hosts; nothing was written")]
    UnsupportedPlatform,
    #[error("the output could not be written: {0}")]
    Io(String),
    /// The file was linked under its final name, but the directory could not be synced: it
    /// exists and is complete, and may not survive a crash.
    #[error("the receipt was published but its directory entry could not be made durable")]
    PublishedUnconfirmed,
    /// After the link, the output name no longer (or not provably) refers to the file that was
    /// written. It was left exactly as found.
    #[error(
        "the receipt was linked, but the output name could not be confirmed to refer to it (it was found to be a different file, or its identity could not be read); the name was left untouched and must not be trusted"
    )]
    LostControl,
}

#[cfg(not(target_os = "linux"))]
pub fn publish_new_private_file(
    _output: &std::path::Path,
    _bytes: &[u8],
    _protected_root: &std::path::Path,
) -> Result<(), PublishError> {
    Err(PublishError::UnsupportedPlatform)
}

#[cfg(target_os = "linux")]
pub use linux::publish_new_private_file;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::Path;

    use super::PublishError;
    use crate::adapters::filesystem::session_authority::open_at;
    use crate::adapters::filesystem::tool_output::cstring;

    fn io(error: std::io::Error) -> PublishError {
        PublishError::Io(error.kind().to_string())
    }

    /// Same directory identity: device and inode.
    fn same(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
        a.dev() == b.dev() && a.ino() == b.ino()
    }

    /// Entries examined at most while scanning the namespace; more means "undetermined".
    const SCAN_LIMIT: usize = 4_000_000;

    /// Whether any directory of the tree under `root` is the directory `target`. Any directory
    /// that cannot be read, or a tree that is too large to finish, is an error (fail closed).
    /// `last_check` marks the scan made right before the link (a test seam pauses at its end).
    fn tree_has(
        root: &Path,
        target: &std::fs::Metadata,
        last_check: bool,
    ) -> std::io::Result<bool> {
        #[cfg(feature = "test-instrumentation")]
        if crate::adapters::filesystem::settle_gate::scan_fails() {
            return Err(std::io::Error::other("injected scan read failure"));
        }
        let mut stack = vec![root.to_path_buf()];
        let mut seen = 0usize;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                seen += 1;
                if seen > SCAN_LIMIT {
                    return Err(std::io::Error::other("namespace too large to scan"));
                }
                let meta = std::fs::symlink_metadata(entry.path())?;
                if !meta.is_dir() {
                    continue;
                }
                if same(&meta, target) {
                    return Ok(true);
                }
                stack.push(entry.path());
            }
        }
        #[cfg(feature = "test-instrumentation")]
        if last_check {
            crate::adapters::filesystem::settle_gate::scan_gate();
        }
        #[cfg(not(feature = "test-instrumentation"))]
        let _ = last_check;
        Ok(false)
    }

    /// Whether the held directory lies under `top` by ancestry: walk `..` from the held
    /// descriptor to the filesystem root.
    fn under(
        held: &File,
        held_meta: &std::fs::Metadata,
        top: &std::fs::Metadata,
    ) -> std::io::Result<bool> {
        let mut cursor = held.try_clone()?;
        let mut here = held_meta.clone();
        loop {
            let parent = open_at(&cursor, "..", libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            let above = parent.metadata()?;
            if same(&above, &here) {
                return Ok(false);
            }
            if same(&above, top) {
                return Ok(true);
            }
            here = above;
            cursor = parent;
        }
    }

    /// Whether the held directory is, or lies under, or is a second view of a directory of, the
    /// protected namespace `root`. `Err` means it could not be determined. `final_check` marks the
    /// check made right before the link: it scans first and walks the ancestry last.
    fn in_protected(held: &File, root: &Path, final_check: bool) -> std::io::Result<bool> {
        let held_meta = held.metadata()?;
        let top = match std::fs::metadata(root) {
            Ok(top) => top,
            // No namespace, nothing to protect.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        if same(&held_meta, &top) {
            return Ok(true);
        }
        let scan = || -> std::io::Result<bool> {
            // A second view of any directory inside the namespace (a bind mount).
            if held_meta.dev() == top.dev() {
                return tree_has(root, &held_meta, final_check);
            }
            Ok(false)
        };
        let ancestry = || under(held, &held_meta, &top);
        let (first, second): (
            &dyn Fn() -> std::io::Result<bool>,
            &dyn Fn() -> std::io::Result<bool>,
        ) = if final_check {
            (&scan, &ancestry)
        } else {
            (&ancestry, &scan)
        };
        Ok(first()? || second()?)
    }

    fn protected(held: &File, root: &Path, final_check: bool) -> Result<(), PublishError> {
        match in_protected(held, root, final_check) {
            Ok(false) => Ok(()),
            Ok(true) => Err(PublishError::ProtectedStore),
            Err(_) => Err(PublishError::ProtectionUndetermined),
        }
    }

    /// An unnamed file in the held directory, private to its owner.
    fn unnamed_file(held: &File) -> Result<File, PublishError> {
        let dot = cstring(".").map_err(io)?;
        // SAFETY: the directory descriptor and the NUL-terminated name are valid.
        let fd = unsafe {
            libc::openat(
                held.as_raw_fd(),
                dot.as_ptr(),
                libc::O_TMPFILE | libc::O_WRONLY | libc::O_CLOEXEC,
                0o600 as libc::c_int,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return Err(match error.raw_os_error() {
                Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL | libc::ENOSYS) => {
                    PublishError::Unsupported
                }
                _ => io(error),
            });
        }
        // SAFETY: `openat` returned a fresh descriptor that nothing else owns.
        Ok(unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) })
    }

    /// Give the unnamed `file` the name `leaf` in `held`, never replacing anything.
    fn link_unnamed(held: &File, file: &File, leaf: &std::ffi::CStr) -> std::io::Result<()> {
        let proc_path = cstring(&format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        // SAFETY: both strings are NUL-terminated and the descriptors are valid.
        let linked = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                proc_path.as_ptr(),
                held.as_raw_fd(),
                leaf.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        };
        if linked == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Device and inode of the entry `name` in `held`, without following a symlink.
    fn entry_identity(held: &File, name: &std::ffi::CStr) -> Option<(u64, u64)> {
        // SAFETY: a zeroed `stat` is a valid out-parameter; the descriptor and name are valid.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            (libc::fstatat(
                held.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            ) == 0)
                .then_some((st.st_dev as u64, st.st_ino as u64))
        }
    }

    /// Write `bytes` as the new private file `output`, refusing an existing entry of any kind and
    /// anything inside the protected namespace rooted at `protected_root`.
    pub fn publish_new_private_file(
        output: &Path,
        bytes: &[u8],
        protected_root: &Path,
    ) -> Result<(), PublishError> {
        let raw = output.as_os_str().as_bytes();
        let (parent, leaf) = match raw.iter().rposition(|b| *b == b'/') {
            None => (&b"."[..], raw),
            Some(0) => (&b"/"[..], &raw[1..]),
            Some(at) => (&raw[..at], &raw[at + 1..]),
        };
        if leaf.is_empty() || leaf == b"." || leaf == b".." || leaf.contains(&0) {
            return Err(PublishError::BadPath);
        }
        let leaf = std::str::from_utf8(leaf).map_err(|_| PublishError::BadPath)?;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(Path::new(std::ffi::OsStr::from_bytes(parent)))
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ENOTDIR)
                {
                    PublishError::BadPath
                } else {
                    io(e)
                }
            })?;
        protected(&held, protected_root, false)?;
        let name = cstring(leaf).map_err(io)?;
        // An existing entry of any kind, a dangling symlink included, is refused up front.
        if entry_identity(&held, &name).is_some() {
            return Err(PublishError::Exists);
        }
        let mut file = unnamed_file(&held)?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(io)?;
        // The identity of what was written, taken before anything is linked.
        let written = file.metadata().map_err(io)?;
        #[cfg(feature = "test-instrumentation")]
        crate::adapters::filesystem::settle_gate::publish_gate();
        // The directory may have been moved into the namespace since the first check; this is
        // the last thing done before the link, and it scans first and walks the ancestry last.
        protected(&held, protected_root, true)?;
        if let Err(e) = link_unnamed(&held, &file, &name) {
            return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
                PublishError::Exists
            } else {
                io(e)
            });
        }
        #[cfg(feature = "test-instrumentation")]
        crate::adapters::filesystem::settle_gate::link_gate();
        // The name must now be the inode that was written and synced. If it is not, or cannot be
        // shown to be, it belongs to someone else: it is left exactly as found.
        if entry_identity(&held, &name) != Some((written.dev(), written.ino())) {
            return Err(PublishError::LostControl);
        }
        #[cfg(feature = "test-instrumentation")]
        let synced = if crate::adapters::filesystem::settle_gate::fail_directory_sync() {
            Err(std::io::Error::other("injected directory sync failure"))
        } else {
            held.sync_all()
        };
        #[cfg(not(feature = "test-instrumentation"))]
        let synced = held.sync_all();
        synced.map_err(|_| PublishError::PublishedUnconfirmed)
    }
}
