//! Descriptor-anchored filesystem checks for the session registry.
//!
//! Every path below is either `/` or `/proc/self/fd/<held directory>/<name>`.
//! The held descriptor, not a string, names the directory, so a rename or
//! symlink swap of an ancestor cannot redirect a later open. The last component
//! is always opened with `O_NOFOLLOW`, and ownership, mode and ACL are read from
//! the opened descriptor (`fstat`/`fgetxattr`), never from a `stat` followed by
//! an independent open.

use std::ffi::OsStr;
use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// A security refusal with fixed, non-echoing wording: hostile registry content
/// is never copied into an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal(pub &'static str);

/// An entry that does not exist, distinguished from an unsafe one.
pub const MISSING: Refusal = Refusal("an entry that is missing");

/// An operational failure (descriptor exhaustion, I/O error): says nothing about
/// whether the entry is valid, so a listing cannot call it stale.
pub const IO: Refusal = Refusal("a filesystem error");

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refusal {}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        match error.raw_os_error() {
            Some(libc::ELOOP) => Refusal("a link where a directory or file was expected"),
            Some(libc::ENOTDIR) => Refusal("an entry of the wrong type"),
            Some(libc::ENOENT) => MISSING,
            Some(libc::EACCES) | Some(libc::EPERM) => Refusal("an entry this account may not open"),
            _ => IO,
        }
    }
}

/// The effective UID the registry must belong to.
pub fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// The UID the kernel shows for every account that this user namespace does not
/// map, both in socket credentials and in file ownership.
pub fn overflow_uid() -> u32 {
    overflow_uid_from(std::fs::read_to_string("/proc/sys/kernel/overflowuid").ok())
}

/// [`overflow_uid`] over the setting's text; the kernel's default when it cannot
/// be read.
pub fn overflow_uid_from(setting: Option<String>) -> u32 {
    const KERNEL_DEFAULT: u32 = 65534;
    setting
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(KERNEL_DEFAULT)
}

/// A process running as the overflow UID cannot tell itself from any unmapped
/// stranger, so no UID comparison below would mean anything: refuse it. The same
/// holds for the ancestor rule when the setting is 0, which shows strangers as root.
pub fn check_own_uid(overflow_uid: u32) -> Result<(), Refusal> {
    if overflow_uid == 0 {
        return Err(Refusal(
            "the kernel is set to show every unmapped account as root (kernel.overflowuid is 0), \
             so directories owned by root cannot be told from a stranger's",
        ));
    }
    if euid() == overflow_uid {
        return Err(Refusal(
            "this process runs as the user ID that the kernel shows for every unmapped \
             account, so it cannot recognize its own sessions; run it under an ordinary user ID",
        ));
    }
    Ok(())
}

/// `/proc/self/fd/<fd>/<name>`: a child of an open directory.
pub fn through(dir: &File, name: impl AsRef<OsStr>) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name.as_ref())
}

/// How strictly a directory is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirPolicy {
    /// An ancestor of the registry: owned by the effective UID or root and not
    /// writable by group or others (a sticky directory such as `/tmp` is the one
    /// exception, because other users cannot replace entries they do not own).
    Ancestor,
    /// The registry and its entries: owned by the effective UID, mode exactly
    /// 0700, no ACL.
    Private,
}

/// Open a directory without following a link in its last component.
pub fn open_dir(path: &Path) -> Result<File, Refusal> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)?)
}

/// Open an existing regular file read-only without following a link. `O_NONBLOCK`
/// keeps a planted FIFO from blocking the open; the type is checked on the
/// descriptor afterwards.
pub fn open_regular(path: &Path) -> Result<File, Refusal> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)?)
}

/// Create a new private (0600) regular file, failing if the name exists.
pub fn create_private_file(path: &Path) -> Result<File, Refusal> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    // The descriptor is ours and the directory is private, so an fchmod here
    // only undoes a restrictive umask; it is not what makes the file private.
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Create a new private (0700) directory and return it opened and verified.
pub fn create_private_dir(path: &Path) -> Result<File, Refusal> {
    DirBuilder::new().mode(0o700).create(path)?;
    let dir = open_dir(path)?;
    dir.set_permissions(Permissions::from_mode(0o700))?;
    check_dir(&dir, DirPolicy::Private)?;
    Ok(dir)
}

/// Judge an opened directory.
pub fn check_dir(dir: &File, policy: DirPolicy) -> Result<(), Refusal> {
    let meta = dir.metadata()?;
    if !meta.is_dir() {
        return Err(Refusal("an entry of the wrong type"));
    }
    let mode = meta.mode() & 0o7777;
    match policy {
        DirPolicy::Ancestor => {
            if meta.uid() != euid() && meta.uid() != 0 {
                return Err(Refusal("a directory owned by another account"));
            }
            let sticky = mode & 0o1000 != 0;
            if mode & 0o022 != 0 && !sticky {
                return Err(Refusal(
                    "a directory another account could replace entries in",
                ));
            }
        }
        DirPolicy::Private => {
            if meta.uid() != euid() {
                return Err(Refusal("a directory owned by another account"));
            }
            if mode != 0o700 {
                return Err(Refusal("a directory whose mode is not 0700"));
            }
            reject_acl(dir)?;
        }
    }
    Ok(())
}

/// Judge an opened regular file: owned by this UID, exactly 0600, one link, no
/// ACL, at most `max_len` bytes.
pub fn check_private_file(file: &File, max_len: u64) -> Result<Metadata, Refusal> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Refusal("an entry of the wrong type"));
    }
    if meta.uid() != euid() {
        return Err(Refusal("a file owned by another account"));
    }
    if meta.mode() & 0o7777 != 0o600 {
        return Err(Refusal("a file whose mode is not 0600"));
    }
    if meta.nlink() != 1 {
        return Err(Refusal("a file with extra hard links"));
    }
    if meta.len() > max_len {
        return Err(Refusal("a file larger than the allowed size"));
    }
    reject_acl(file)?;
    Ok(meta)
}

/// Judge the mesh socket without following it: a socket, owned by this UID,
/// mode exactly 0600.
pub fn check_socket(path: &Path) -> Result<(), Refusal> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(Refusal("an entry of the wrong type"));
    }
    if meta.uid() != euid() {
        return Err(Refusal("a socket owned by another account"));
    }
    if meta.mode() & 0o7777 != 0o600 {
        return Err(Refusal("a socket whose mode is not 0600"));
    }
    reject_acl_at(path)
}

/// Fail closed when the descriptor carries an access or default ACL, or when
/// that cannot be read: group or named-user access would widen the boundary.
fn reject_acl(file: &File) -> Result<(), Refusal> {
    for name in ACL_ATTRIBUTES {
        // SAFETY: the descriptor is open for the call and a null buffer of size
        // zero only asks for the attribute's length.
        let length =
            unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
        acl_answer(length)?;
    }
    Ok(())
}

/// [`reject_acl`] for a socket, which cannot be opened: the attribute is read
/// from the entry itself, not through a link.
fn reject_acl_at(path: &Path) -> Result<(), Refusal> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Refusal("an entry of the wrong type"))?;
    for name in ACL_ATTRIBUTES {
        // SAFETY: `path` and `name` are NUL-terminated and outlive the call; a null
        // buffer of size zero only asks for the attribute's length.
        let length =
            unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        acl_answer(length)?;
    }
    Ok(())
}

const ACL_ATTRIBUTES: [&std::ffi::CStr; 2] =
    [c"system.posix_acl_access", c"system.posix_acl_default"];

/// Present attribute: refuse. Absent or unsupported: fine. A failed read is an
/// operational error ([`IO`]), so a listing reports it as incomplete.
fn acl_answer(length: isize) -> Result<(), Refusal> {
    if length >= 0 {
        return Err(Refusal("an entry with an access control list"));
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ENODATA) | Some(libc::EOPNOTSUPP) => Ok(()),
        _ => Err(IO),
    }
}

/// Take an exclusive `flock` without waiting. `Ok(false)` means another open
/// file description holds it.
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: the descriptor is open for the call.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(error)
    }
}

/// Take an exclusive `flock`, waiting for the holder. Used only for the short
/// registry publish/reap critical section.
pub fn lock_exclusive(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: the descriptor is open for the call.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}
