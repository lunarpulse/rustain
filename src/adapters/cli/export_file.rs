//! Private-file sink for `rustain export --file PATH` (Story 23.8 AC5).
//!
//! The bundle is serialised once, written to a `0600` temporary in the pinned
//! parent directory, synced, and published with an atomic *no-replace* rename.
//! Nothing here needs credentials, a network or the `otlp-http` feature, and
//! nothing here opens, writes or locks the usage/trace sources.
//!
//! Every error is a fixed string: no path, OS error text or record content.

use std::path::Path;

use crate::adapters::ledger::export_reader::ExportBundleV1;

const BAD_PATH: &str = "--file must name a new file in an existing directory";
const UNSAFE_PARENT: &str = "export directory must be owned by you and not writable by others";
const EXISTS: &str = "export file already exists";
const WRITE_FAILED: &str = "could not write export file";
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const UNSUPPORTED: &str = "file export is not supported on this platform";

/// Cheap syntactic check, run before any source is read.
pub(super) fn check_target(path: &Path) -> Result<(), &'static str> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::split(path).map(|_| ())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(UNSUPPORTED)
    }
}

/// Serialise `bundle` as one UTF-8 JSON document plus LF and publish it at
/// `path` without replacing anything.
pub(super) fn write_private_bundle(
    path: &Path,
    bundle: &ExportBundleV1,
) -> Result<(), &'static str> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut bytes = serde_json::to_vec(bundle).map_err(|_| WRITE_FAILED)?;
        bytes.push(b'\n');
        unix::publish(path, &bytes)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (path, bundle);
        Err(UNSUPPORTED)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::{BAD_PATH, EXISTS, UNSAFE_PARENT, WRITE_FAILED};
    use crate::adapters::ledger::record_authority::{
        check_export_dir_acl, check_export_file, check_export_location,
    };

    static TMP_SEQ: AtomicU32 = AtomicU32::new(0);

    /// Split into (parent path, file name), rejecting anything that is not a
    /// plain trailing file name.
    pub(super) fn split(path: &Path) -> Result<(&Path, &OsStr), &'static str> {
        let bytes = path.as_os_str().as_bytes();
        if bytes.is_empty() || bytes == b"-" || bytes.ends_with(b"/") || bytes.contains(&0) {
            return Err(BAD_PATH);
        }
        let name = path.file_name().ok_or(BAD_PATH)?;
        // `Path::file_name` normalises `a/.`; the raw last segment must match.
        if bytes.rsplit(|b| *b == b'/').next() != Some(name.as_bytes()) {
            return Err(BAD_PATH);
        }
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        Ok((parent, name))
    }

    fn openat(
        dir: &File,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::mode_t,
    ) -> std::io::Result<File> {
        // SAFETY: valid directory descriptor and NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor that we own.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// An ancestor handle is trusted only when it is a directory owned by this
    /// user or root and no one else can rename or replace entries in it: no
    /// group/other write bit, except a root-owned sticky directory (`/tmp`).
    fn trusted_ancestor(meta: &std::fs::Metadata, euid: u32) -> bool {
        let owner_ok = meta.uid() == euid || meta.uid() == 0;
        let writable = meta.mode() & 0o022 != 0;
        let sticky_root = meta.mode() & 0o1000 != 0 && meta.uid() == 0;
        meta.is_dir() && owner_ok && (!writable || sticky_root)
    }

    /// Open the parent directory component by component: every component is
    /// opened `O_NOFOLLOW|O_DIRECTORY` relative to the previous descriptor, so
    /// no symlink anywhere on the path is ever traversed and the final
    /// descriptor pins the directory. Every ancestor handle (including the
    /// starting root or working directory) must be trusted; the final
    /// directory must additionally be owned by us and closed to others.
    fn open_parent(parent: &Path) -> Result<File, &'static str> {
        use std::path::Component;
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let start = if parent.is_absolute() { "/" } else { "." };
        let mut dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(start)
            .map_err(|_| BAD_PATH)?;
        check_export_dir_acl(&dir)?;
        for component in parent.components() {
            let name = match component {
                Component::RootDir | Component::CurDir => continue,
                Component::ParentDir => CString::new(".."),
                Component::Normal(n) => CString::new(n.as_bytes()),
                Component::Prefix(_) => return Err(BAD_PATH),
            }
            .map_err(|_| BAD_PATH)?;
            let meta = dir.metadata().map_err(|_| BAD_PATH)?;
            if !trusted_ancestor(&meta, euid) {
                return Err(UNSAFE_PARENT);
            }
            dir =
                openat(&dir, &name, libc::O_RDONLY | libc::O_DIRECTORY, 0).map_err(|_| BAD_PATH)?;
            check_export_dir_acl(&dir)?;
        }
        let meta = dir.metadata().map_err(|_| BAD_PATH)?;
        if !meta.is_dir() || meta.uid() != euid || meta.mode() & 0o022 != 0 {
            return Err(UNSAFE_PARENT);
        }
        Ok(dir)
    }

    pub(super) fn publish(path: &Path, bytes: &[u8]) -> Result<(), &'static str> {
        let (parent, name) = split(path)?;
        let dir = open_parent(parent)?;
        check_export_location(&dir, name)?;
        let name = CString::new(name.as_bytes()).map_err(|_| BAD_PATH)?;
        publish_no_replace(&dir, &name, bytes)
    }

    fn unlink(dir: &File, name: &CStr) {
        // SAFETY: removes only the scratch name we created.
        unsafe {
            libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0);
        }
    }

    /// Atomic exclusive publish. Filesystems without an exclusive rename fail
    /// closed (the scratch file is removed by the caller); there is no
    /// two-name link fallback.
    #[cfg(target_os = "linux")]
    fn rename_noreplace(dir: &File, tmp: &CStr, target: &CStr) -> std::io::Result<()> {
        // SAFETY: valid descriptor and names, each a single entry below `dir`.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                dir.as_raw_fd(),
                tmp.as_ptr(),
                dir.as_raw_fd(),
                target.as_ptr(),
                libc::RENAME_NOREPLACE as libc::c_uint,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    #[cfg(target_os = "macos")]
    fn rename_noreplace(dir: &File, tmp: &CStr, target: &CStr) -> std::io::Result<()> {
        let fd = dir.as_raw_fd();
        // SAFETY: valid descriptor and names, each a single entry below `dir`.
        let rc =
            unsafe { libc::renameatx_np(fd, tmp.as_ptr(), fd, target.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Write `bytes` to a private temp in `dir` and publish it as `target`
    /// only if `target` does not exist. Removes only our own temp on failure.
    pub(super) fn publish_no_replace(
        dir: &File,
        target: &CStr,
        bytes: &[u8],
    ) -> Result<(), &'static str> {
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        for _ in 0..64 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let tmp = CString::new(format!(
                ".rustain-export-{}-{}-{nanos}.tmp",
                std::process::id(),
                TMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ))
            .expect("no NUL");
            let mut file = match openat(
                dir,
                &tmp,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                0o600,
            ) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(WRITE_FAILED),
            };
            let result = (|| -> Result<(), &'static str> {
                // SAFETY: valid descriptor we own.
                if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
                    return Err(WRITE_FAILED);
                }
                let m = file.metadata().map_err(|_| WRITE_FAILED)?;
                if !m.is_file() || m.nlink() != 1 || m.uid() != euid {
                    return Err(WRITE_FAILED);
                }
                check_export_file(&file)?;
                file.write_all(bytes).map_err(|_| WRITE_FAILED)?;
                file.sync_all().map_err(|_| WRITE_FAILED)?;
                rename_noreplace(dir, &tmp, target).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        EXISTS
                    } else {
                        WRITE_FAILED
                    }
                })
            })();
            drop(file);
            if result.is_err() {
                unlink(dir, &tmp);
            } else {
                let _ = dir.sync_all(); // best effort: the file is already published
            }
            return result;
        }
        Err(WRITE_FAILED)
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::unix::{publish_no_replace, split};
    use super::*;
    use std::ffi::CString;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn dir_fd(p: &Path) -> std::fs::File {
        std::fs::File::open(p).unwrap()
    }

    #[test]
    fn split_accepts_plain_names_and_rejects_the_rest() {
        assert!(split(Path::new("out.json")).is_ok());
        assert!(split(Path::new("/tmp/x/out.json")).is_ok());
        for bad in ["", "-", "dir/", "a/.", "a/..", "..", "."] {
            assert_eq!(split(Path::new(bad)), Err(BAD_PATH), "{bad:?}");
        }
    }

    #[test]
    fn publishes_complete_private_file_and_leaves_no_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = dir_fd(tmp.path());
        let name = CString::new("bundle.json").unwrap();
        publish_no_replace(&dir, &name, b"{\"v\":1}\n").unwrap();
        let target = tmp.path().join("bundle.json");
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":1}\n");
        assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn never_replaces_an_existing_file_or_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = dir_fd(tmp.path());
        std::fs::write(tmp.path().join("a.json"), b"keep").unwrap();
        std::os::unix::fs::symlink("nowhere", tmp.path().join("b.json")).unwrap();
        for n in ["a.json", "b.json"] {
            let name = CString::new(n).unwrap();
            assert_eq!(publish_no_replace(&dir, &name, b"new"), Err(EXISTS));
        }
        assert_eq!(std::fs::read(tmp.path().join("a.json")).unwrap(), b"keep");
        assert!(
            std::fs::symlink_metadata(tmp.path().join("b.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);
    }

    #[test]
    fn refuses_group_writable_parent_and_symlinked_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let open = base.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(
            super::unix::publish(&open.join("x.json"), b"{}\n"),
            Err(UNSAFE_PARENT)
        );
        assert!(!open.join("x.json").exists());

        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            super::unix::publish(&link.join("x.json"), b"{}\n"),
            Err(BAD_PATH)
        );
        assert!(!real.join("x.json").exists());

        // A symlink in an ancestor position is refused too.
        let sub = real.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            super::unix::publish(&link.join("sub").join("x.json"), b"{}\n"),
            Err(BAD_PATH)
        );
        assert!(!sub.join("x.json").exists());
    }

    #[test]
    fn refuses_an_untrusted_ancestor_even_when_the_parent_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        let wide = tmp.path().canonicalize().unwrap().join("wide");
        let leaf = wide.join("leaf");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(
            super::unix::publish(&leaf.join("x.json"), b"{}\n"),
            Err(UNSAFE_PARENT)
        );
        assert!(!leaf.join("x.json").exists());
    }
}
