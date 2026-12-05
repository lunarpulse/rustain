//! Private read/append authority for the opt-in local trace store (story 23-8, AC3/AC4).
//!
//! Descriptor-pinned, no-follow access to `<data>/traces/<key>.jsonl` (private, written by
//! [`append_trace_in`]) and to the usage ledger `<data>/usage/<key>.jsonl` (read only).
//! Nothing here exposes a handle, a path or an OS error: callers get rows through a closure
//! or a fixed [`Fault`] class, so no mutable authority escapes this module.
//!
//! Rules enforced on every open:
//! * the data path is walked component by component with `O_NOFOLLOW|O_DIRECTORY`; ancestors
//!   must be owned by the effective user or root and not group/other-writable (a sticky
//!   directory is accepted); the data directory itself is owned by the effective user and not
//!   group/other-writable;
//! * `traces/` is exactly `0700` and its files exactly `0600`; `usage/` and its files may be
//!   the stock owner-controlled `0755`/`0644` or stricter (never executable, never group/other
//!   writable); files are ordinary, singly linked, owned by the effective user and on the data
//!   directory's mount; permissions are never repaired. Any extended ACL (macOS
//!   `ACL_TYPE_EXTENDED`, Linux POSIX ACL xattrs) on a pinned store object, or one that cannot
//!   be inspected, is a refusal;
//! * descriptors are opened non-blocking, so a FIFO or device cannot stall the caller; Linux
//!   and macOS share the Unix descriptor, owner, `flock` and `pread` mechanics. Mount identity
//!   is the kernel mount id from `/proc/self/fdinfo` on Linux and the `fstatfs` filesystem id
//!   plus mount point on macOS; a missing proof fails closed. Other platforms get
//!   [`Fault::Unsupported`];
//! * a nonblocking `flock` on the trace directory serializes the cap check plus append
//!   (exclusive) against readers taking their length snapshot (shared). Nothing waits, in
//!   process or across processes: a contended record is skipped by the caller;
//! * an existing trace record is identified by its byte-exact directory entry name (a bounded
//!   scan of at most 64 entries on a private cursor, under the directory lock), so a
//!   case-insensitive filesystem never aliases another session's file; a case-folded alias or
//!   an over-bound directory is refused. A first append that fails after creating its file
//!   removes only that entry;
//!
//! Only the writer creates the data and trace directories.

#![cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(dead_code, unused_imports)
)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

/// Trace file cap: bytes.
pub(super) const TRACE_MAX_BYTES: u64 = 1 << 20;
/// Trace file cap: rows.
pub(super) const TRACE_MAX_ROWS: usize = 2048;
/// Trace row cap: bytes, excluding the line feed.
pub(super) const TRACE_MAX_LINE: usize = 512;
/// Trace directory cap: session files.
pub(super) const TRACE_MAX_FILES: usize = 64;
/// Usage file cap: bytes.
pub(super) const USAGE_MAX_BYTES: u64 = 4 << 20;
/// Usage file cap: rows.
pub(super) const USAGE_MAX_ROWS: usize = 4096;
/// Usage row cap: bytes, excluding the line feed.
pub(super) const USAGE_MAX_LINE: usize = 16 << 10;
/// Longest accepted session key.
const KEY_MAX: usize = 128;

/// Which store a read targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Usage,
    Trace,
}

impl Source {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dir(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Trace => "traces",
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn policy(self) -> Policy {
        match self {
            Self::Usage => Policy::Stock,
            Self::Trace => Policy::Private,
        }
    }

    fn max_bytes(self) -> u64 {
        match self {
            Self::Usage => USAGE_MAX_BYTES,
            Self::Trace => TRACE_MAX_BYTES,
        }
    }

    fn max_rows(self) -> usize {
        match self {
            Self::Usage => USAGE_MAX_ROWS,
            Self::Trace => TRACE_MAX_ROWS,
        }
    }

    fn max_line(self) -> usize {
        match self {
            Self::Usage => USAGE_MAX_LINE,
            Self::Trace => TRACE_MAX_LINE,
        }
    }
}

/// Why an operation did not complete. A closed set: no path, OS text or parser text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fault {
    /// The store could not be opened or read for a reason other than unsafety.
    Unavailable,
    /// Symlink, wrong type/owner/mode/link count/mount, or a rejected key.
    Unsafe,
    /// Torn, blank, shrunk, invalid or foreign row.
    Corrupt,
    /// A read exceeded a cap.
    TooLarge,
    /// A write would exceed a cap; existing bytes are untouched.
    Full,
    /// Another process holds the directory lock.
    Busy,
    /// No private authority on this platform.
    #[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
    Unsupported,
}

impl Fault {
    pub(super) const fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "local trace store unavailable",
            Self::Unsafe => "local trace store failed a safety check",
            Self::Corrupt => "local trace store holds an invalid row",
            Self::TooLarge => "local trace store exceeds its limits",
            Self::Full => "local trace store is full",
            Self::Busy => "local trace store is busy",
            Self::Unsupported => "private local trace store unsupported on this platform",
        }
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// A session key is the ledger key: `sanitize_id` characters, at most 128 bytes. Anything
/// else is rejected, never rewritten.
pub(super) fn valid_key(key: &str) -> bool {
    key.len() <= KEY_MAX && crate::infrastructure::utils::sanitize_id(key).is_ok()
}

/// Which owner-controlled mode set an object must satisfy.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy)]
enum Policy {
    /// `0700` directory / `0600` file or stricter.
    Private,
    /// Not group/other-writable (stock `0755`/`0644`).
    Stock,
}

/// Resolve the data directory without creating it.
fn data_dir() -> Result<std::path::PathBuf, Fault> {
    crate::infrastructure::paths::data_dir_path().map_err(|_| Fault::Unavailable)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use imp::EXPORT_UNPROVEN;

/// Check the pinned export parent directory and file name against the local record stores
/// (story 23-8, AC4). `parent` is a descriptor the caller already opened without following
/// links. Refused: a name that is not one plain component; the reserved `usage`/`traces`
/// basenames in the data directory (even when that store does not exist yet); a parent that is
/// a store directory or sits below one (found by walking `..` from the pinned descriptor,
/// comparing device and inode, so a bind-mount or alias view is the same object); a parent on
/// the data directory's device but another mount, or on another device or mount at all, since
/// no topology proof of disjointness exists. Only the same device and the same verified mount
/// is accepted. A missing data directory has no stores to overlap.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn check_export_location(
    parent: &std::fs::File,
    filename: &std::ffi::OsStr,
) -> Result<(), &'static str> {
    let data = data_dir().map_err(|_| EXPORT_UNPROVEN)?;
    imp::check_export_location_in(&data, parent, filename)
}

/// Assert a freshly created export temp file is private before any byte is written: a regular
/// file owned by the effective user, singly linked, mode exactly `0600`, carrying no extended
/// ACL (macOS) or POSIX ACL (Linux), or an ACL state that cannot be read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn check_export_file(file: &std::fs::File) -> Result<(), &'static str> {
    imp::check_export_file(file)
}

/// Assert an output directory descriptor carries no extended ACL (and that state is readable).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn check_export_dir_acl(dir: &std::fs::File) -> Result<(), &'static str> {
    imp::check_export_dir_acl(dir)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn check_export_dir_acl(_dir: &std::fs::File) -> Result<(), &'static str> {
    Err("private export files are unsupported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn check_export_location(
    _parent: &std::fs::File,
    _filename: &std::ffi::OsStr,
) -> Result<(), &'static str> {
    Err("private export files are unsupported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn check_export_file(_file: &std::fs::File) -> Result<(), &'static str> {
    Err("private export files are unsupported on this platform")
}

/// Append one canonical row to `<data>/traces/<key>.jsonl`. `valid` judges every existing
/// row (schema check before append); `line` carries no line feed.
pub(super) fn append_trace(
    key: &str,
    line: &[u8],
    valid: &dyn Fn(&[u8]) -> bool,
) -> Result<(), Fault> {
    append_trace_in(&data_dir()?, key, line, valid)
}

/// Visit every row of the snapshot of one source file, in order. A missing source visits
/// nothing. Never creates anything.
pub(super) fn read_rows(
    source: Source,
    key: &str,
    f: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
) -> Result<(), Fault> {
    read_rows_in(&data_dir()?, source, key, f)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn append_trace_in(
    data_dir: &Path,
    key: &str,
    line: &[u8],
    valid: &dyn Fn(&[u8]) -> bool,
) -> Result<(), Fault> {
    imp::append_trace_in(data_dir, key, line, valid)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn read_rows_in(
    data_dir: &Path,
    source: Source,
    key: &str,
    f: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
) -> Result<(), Fault> {
    imp::read_rows_in(data_dir, source, key, f)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn append_trace_in(
    _data_dir: &std::path::Path,
    _key: &str,
    _line: &[u8],
    _valid: &dyn Fn(&[u8]) -> bool,
) -> Result<(), Fault> {
    Err(Fault::Unsupported)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn read_rows_in(
    _data_dir: &std::path::Path,
    _source: Source,
    _key: &str,
    _f: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
) -> Result<(), Fault> {
    Err(Fault::Unsupported)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod imp {
    use super::*;
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
    use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};
    use std::path::Component;

    /// Why an export destination cannot be shown disjoint from the record stores.
    pub(super) const EXPORT_UNPROVEN: &str =
        "export destination cannot be proven separate from the local record stores";
    pub(super) const EXPORT_OVERLAP: &str = "export destination overlaps the local record stores";
    pub(super) const EXPORT_NAME: &str = "export file name is not allowed";
    pub(super) const EXPORT_FILE: &str = "export file failed its private-mode check";
    /// Deepest `..` chain walked before the proof is abandoned.
    const WALK_MAX: usize = 4096;

    fn classify(e: &std::io::Error) -> Fault {
        match e.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR | libc::ENXIO | libc::EISDIR) => Fault::Unsafe,
            _ => Fault::Unavailable,
        }
    }

    fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    fn cname(name: &[u8]) -> Result<CString, Fault> {
        CString::new(name).map_err(|_| Fault::Unsafe)
    }

    fn openat(
        dir: &File,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::c_uint,
    ) -> std::io::Result<File> {
        // SAFETY: the directory descriptor and NUL-terminated name are valid for the call.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                mode,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor that nothing else owns.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Create a private directory; an existing one is not an error (it is validated after).
    fn mkdirat(dir: &File, name: &CStr) -> std::io::Result<()> {
        // SAFETY: the directory descriptor and NUL-terminated name are valid for the call.
        if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        Ok(())
    }

    fn same_mount(a: &File, b: &File) -> Result<bool, Fault> {
        if a.metadata().map_err(|_| Fault::Unavailable)?.dev()
            != b.metadata().map_err(|_| Fault::Unavailable)?.dev()
        {
            return Ok(false);
        }
        mount_identity_equal(a, b)
    }

    /// Linux: the kernel's mount id from `/proc/self/fdinfo`, read into stack buffers.
    #[cfg(target_os = "linux")]
    fn mount_identity_equal(a: &File, b: &File) -> Result<bool, Fault> {
        fn mount_id(file: &File) -> Result<u64, Fault> {
            use std::io::Read;
            let mut path = [0u8; 48];
            let mut cursor = &mut path[..];
            write!(cursor, "/proc/self/fdinfo/{}", file.as_raw_fd())
                .map_err(|_| Fault::Unavailable)?;
            let used = 48 - cursor.len();
            let path = Path::new(std::ffi::OsStr::from_bytes(&path[..used]));
            let mut info = [0u8; 1024];
            let n = File::open(path)
                .and_then(|mut f| f.read(&mut info))
                .map_err(|_| Fault::Unavailable)?;
            info[..n]
                .split(|b| *b == b'\n')
                .find_map(|line| line.strip_prefix(b"mnt_id:"))
                .and_then(|id| std::str::from_utf8(id).ok())
                .and_then(|id| id.trim().parse().ok())
                .ok_or(Fault::Unavailable)
        }
        Ok(mount_id(a)? == mount_id(b)?)
    }

    /// macOS: `fstatfs` filesystem id and mount point of each descriptor (no `/proc`). An
    /// error is a failed proof, never a pass.
    #[cfg(target_os = "macos")]
    fn mount_identity_equal(a: &File, b: &File) -> Result<bool, Fault> {
        fn identity(file: &File) -> Result<(Vec<u8>, [libc::c_char; 1024]), Fault> {
            let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: valid descriptor; `st` is a writable statfs.
            if unsafe { libc::fstatfs(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
                return Err(Fault::Unavailable);
            }
            // SAFETY: fstatfs succeeded and initialised the struct.
            let st = unsafe { st.assume_init() };
            // SAFETY: the fsid is plain data; its bytes are compared, not interpreted.
            let fsid = unsafe {
                std::slice::from_raw_parts(
                    std::ptr::addr_of!(st.f_fsid).cast::<u8>(),
                    std::mem::size_of_val(&st.f_fsid),
                )
            }
            .to_vec();
            Ok((fsid, st.f_mntonname))
        }
        Ok(identity(a)? == identity(b)?)
    }

    /// A pinned trusted ancestor: owned by the effective user or root, not group/other
    /// writable unless sticky, and carrying no extended ACL (an unreadable ACL state refuses).
    fn trusted_ancestor(dir: &File) -> Result<(), Fault> {
        let meta = dir.metadata().map_err(|_| Fault::Unavailable)?;
        let owner = meta.uid() == euid() || meta.uid() == 0;
        let sealed = meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0;
        if !(owner && sealed) || extended_authority(dir)? {
            return Err(Fault::Unsafe);
        }
        Ok(())
    }

    fn check_dir(dir: &File, data: Option<&File>, policy: Policy) -> Result<(), Fault> {
        let meta = dir.metadata().map_err(|_| Fault::Unavailable)?;
        let mode_ok = match policy {
            Policy::Private => meta.mode() & 0o7777 == 0o700,
            Policy::Stock => meta.mode() & 0o7022 == 0,
        };
        if !meta.is_dir() || meta.uid() != euid() || !mode_ok {
            return Err(Fault::Unsafe);
        }
        if extended_authority(dir)? {
            return Err(Fault::Unsafe);
        }
        if let Some(data) = data {
            if !same_mount(dir, data)? {
                return Err(Fault::Unsafe);
            }
        }
        Ok(())
    }

    fn check_file(file: &File, data: &File, policy: Policy) -> Result<(), Fault> {
        let meta = file.metadata().map_err(|_| Fault::Unavailable)?;
        let mode_ok = match policy {
            Policy::Private => meta.mode() & 0o7777 == 0o600,
            // Owner read/write plus group/other read at most: never executable or special.
            Policy::Stock => meta.mode() & 0o7133 == 0,
        };
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != euid() || !mode_ok {
            return Err(Fault::Unsafe);
        }
        if extended_authority(file)? {
            return Err(Fault::Unsafe);
        }
        if !same_mount(file, data)? {
            return Err(Fault::Unsafe);
        }
        Ok(())
    }

    /// Whether the pinned descriptor carries an ACL beyond its mode bits. Linux: a POSIX ACL
    /// xattr (a minimal ACL is never stored, so presence is extended authority); `ENODATA` is
    /// absence, `EOPNOTSUPP` is absence only on tmpfs/ramfs. Any other failure is unverifiable.
    #[cfg(target_os = "linux")]
    fn extended_authority(file: &File) -> Result<bool, Fault> {
        for name in [c"system.posix_acl_access", c"system.posix_acl_default"] {
            // SAFETY: valid descriptor and name; a null buffer with size 0 only queries the size.
            let n = unsafe {
                libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0)
            };
            if n >= 0 {
                return Ok(true);
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ENODATA) => {}
                // Unsupported xattrs prove "no ACL" only on a filesystem whose native model
                // has no ACL storage; anything else is unverifiable and refused.
                Some(libc::EOPNOTSUPP) if no_acl_native_fs(file) => {}
                _ => return Err(Fault::Unavailable),
            }
        }
        Ok(false)
    }

    /// tmpfs and ramfs: a kernel built without their ACL support answers `EOPNOTSUPP` because
    /// the filesystem cannot hold an ACL. Every other type, or a failed query, is not proof.
    #[cfg(target_os = "linux")]
    fn no_acl_native_fs(file: &File) -> bool {
        const TMPFS_MAGIC: u64 = 0x0102_1994;
        const RAMFS_MAGIC: u64 = 0x8584_58f6;
        let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: valid descriptor; `st` is a writable statfs.
        if unsafe { libc::fstatfs(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: fstatfs succeeded and initialised the struct.
        let kind = unsafe { st.assume_init() }.f_type as u64;
        kind == TMPFS_MAGIC || kind == RAMFS_MAGIC
    }

    /// macOS: the effective extended ACL of the descriptor. No ACL (`ENOENT`) is the only
    /// accepted answer; any entry, or an error, is refused.
    #[cfg(target_os = "macos")]
    fn extended_authority(file: &File) -> Result<bool, Fault> {
        const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
        unsafe extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, ty: libc::c_int) -> *mut libc::c_void;
            fn acl_free(obj: *mut libc::c_void) -> libc::c_int;
        }
        // SAFETY: valid descriptor; a non-null result is released with acl_free.
        let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ENOENT) => Ok(false),
                _ => Err(Fault::Unavailable),
            };
        }
        // SAFETY: `acl` came from acl_get_fd_np and is freed exactly once.
        unsafe { acl_free(acl) };
        Ok(true)
    }

    fn identity(file: &File) -> Result<(u64, u64), &'static str> {
        let meta = file.metadata().map_err(|_| EXPORT_UNPROVEN)?;
        Ok((meta.dev(), meta.ino()))
    }

    fn store_identity(data: &File, name: &str) -> Result<Option<(u64, u64)>, &'static str> {
        let name = cname(name.as_bytes()).map_err(|_| EXPORT_UNPROVEN)?;
        match openat(data, &name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            Ok(dir) => identity(&dir).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(EXPORT_UNPROVEN),
        }
    }

    pub(super) fn check_export_location_in(
        data_dir: &Path,
        parent: &File,
        name: &OsStr,
    ) -> Result<(), &'static str> {
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
            return Err(EXPORT_NAME);
        }
        if bytes.contains(&0) {
            return Err(EXPORT_NAME);
        }
        let parent_meta = parent.metadata().map_err(|_| EXPORT_UNPROVEN)?;
        if !parent_meta.is_dir() {
            return Err(EXPORT_UNPROVEN);
        }
        let Some(data) = open_dir_chain(data_dir, false).map_err(|_| EXPORT_UNPROVEN)? else {
            return Ok(());
        };
        check_dir(&data, None, Policy::Stock).map_err(|_| EXPORT_UNPROVEN)?;
        let data_id = identity(&data)?;
        let stores = [
            store_identity(&data, Source::Usage.dir())?,
            store_identity(&data, Source::Trace.dir())?,
        ];
        let reserved = [Source::Usage.dir(), Source::Trace.dir()]
            .iter()
            .any(|r| bytes.eq_ignore_ascii_case(r.as_bytes()));
        let up = cname(b"..").map_err(|_| EXPORT_UNPROVEN)?;
        let mut cur = parent.try_clone().map_err(|_| EXPORT_UNPROVEN)?;
        let mut id = identity(&cur)?;
        let mut reached_root = false;
        for depth in 0..=WALK_MAX {
            if stores.contains(&Some(id)) {
                return Err(EXPORT_OVERLAP);
            }
            if depth == 0 && id == data_id && reserved {
                return Err(EXPORT_OVERLAP);
            }
            let next = openat(&cur, &up, libc::O_RDONLY | libc::O_DIRECTORY, 0)
                .map_err(|_| EXPORT_UNPROVEN)?;
            let next_id = identity(&next)?;
            if next_id == id {
                reached_root = true;
                break;
            }
            cur = next;
            id = next_id;
        }
        if !reached_root {
            return Err(EXPORT_UNPROVEN);
        }
        // Only the same device AND the same verified mount is accepted. Any other view (another
        // device, another mount, or unreadable mount evidence) has no topology proof here.
        let same_dev = parent_meta.dev() == data.metadata().map_err(|_| EXPORT_UNPROVEN)?.dev();
        let same = mount_identity_equal(parent, &data).map_err(|_| EXPORT_UNPROVEN)?;
        if !(same_dev && same) {
            return Err(EXPORT_UNPROVEN);
        }
        Ok(())
    }

    pub(super) fn check_export_file(file: &File) -> Result<(), &'static str> {
        let meta = file.metadata().map_err(|_| EXPORT_FILE)?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != euid()
            || meta.mode() & 0o7777 != 0o600
        {
            return Err(EXPORT_FILE);
        }
        match extended_authority(file) {
            Ok(false) => Ok(()),
            _ => Err(EXPORT_FILE),
        }
    }

    /// The export output directory must carry no extended ACL; unreadable state refuses.
    pub(super) fn check_export_dir_acl(dir: &File) -> Result<(), &'static str> {
        match extended_authority(dir) {
            Ok(false) => Ok(()),
            _ => Err("export directory failed its ACL check"),
        }
    }

    /// Walk an absolute path without following links. `Ok(None)`: a component is missing and
    /// creation was not requested. Missing components are created `0700` when `create`.
    fn open_dir_chain(path: &Path, create: bool) -> Result<Option<File>, Fault> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(Fault::Unsafe);
        }
        let mut names = Vec::new();
        for part in parts {
            match part {
                Component::Normal(name) => names.push(name),
                _ => return Err(Fault::Unsafe),
            }
        }
        let mut cur = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open("/")
            .map_err(|e| classify(&e))?;
        trusted_ancestor(&cur)?;
        for (i, name) in names.iter().enumerate() {
            let name = cname(name.as_bytes())?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY;
            let next = match openat(&cur, &name, flags, 0) {
                Ok(dir) => dir,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    mkdirat(&cur, &name).map_err(|e| classify(&e))?;
                    openat(&cur, &name, flags, 0).map_err(|e| classify(&e))?
                }
                Err(e) => return Err(classify(&e)),
            };
            if i + 1 < names.len() {
                trusted_ancestor(&next)?;
            }
            cur = next;
        }
        Ok(Some(cur))
    }

    fn open_subdir(
        data: &File,
        name: &str,
        create: bool,
        policy: Policy,
    ) -> Result<Option<File>, Fault> {
        let name = cname(name.as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let dir = match openat(data, &name, flags, 0) {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                mkdirat(data, &name).map_err(|e| classify(&e))?;
                openat(data, &name, flags, 0).map_err(|e| classify(&e))?
            }
            Err(e) => return Err(classify(&e)),
        };
        check_dir(&dir, Some(data), policy)?;
        Ok(Some(dir))
    }

    /// A nonblocking `flock` on a directory descriptor, released on drop.
    struct DirLock<'a>(&'a File);

    impl<'a> DirLock<'a> {
        fn acquire(dir: &'a File, exclusive: bool) -> Result<Self, Fault> {
            let op = (if exclusive {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            }) | libc::LOCK_NB;
            loop {
                // SAFETY: the descriptor is valid and owned by `dir` for the whole call.
                if unsafe { libc::flock(dir.as_raw_fd(), op) } == 0 {
                    return Ok(Self(dir));
                }
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EWOULDBLOCK) => return Err(Fault::Busy),
                    _ => return Err(Fault::Unavailable),
                }
            }
        }
    }

    impl Drop for DirLock<'_> {
        fn drop(&mut self) {
            // SAFETY: the descriptor is valid; unlocking cannot invalidate it.
            unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
    }

    #[cfg(target_os = "linux")]
    fn errno_slot() -> *mut libc::c_int {
        // SAFETY: returns the calling thread's errno location.
        unsafe { libc::__errno_location() }
    }

    #[cfg(target_os = "macos")]
    fn errno_slot() -> *mut libc::c_int {
        // SAFETY: returns the calling thread's errno location.
        unsafe { libc::__error() }
    }

    struct Scan {
        /// Non-dot entries seen, stopping at `limit + 1`.
        count: usize,
        /// Whether an entry equals the target bytes exactly.
        exact: bool,
    }

    /// Scan a pinned directory once. The stream is built on a fresh open of `.` relative to
    /// the held descriptor (its own cursor, the same inode), so no shared offset is disturbed.
    /// Stops after `limit + 1` entries; no allocation. Any stream error fails the scan.
    fn scan_entries(dir: &File, target: &[u8], limit: usize) -> Result<Scan, Fault> {
        let own =
            openat(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0).map_err(|e| classify(&e))?;
        let fd = own.into_raw_fd();
        // SAFETY: `fd` is a fresh directory descriptor; on success the stream owns it.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            // SAFETY: fdopendir failed, so `fd` is still ours to close.
            unsafe { libc::close(fd) };
            return Err(Fault::Unavailable);
        }
        let mut scan = Scan {
            count: 0,
            exact: false,
        };
        let mut outcome = Ok(());
        while scan.count <= limit {
            // SAFETY: errno slot is thread-local; `stream` is live; the entry is read before
            // the next readdir call.
            let entry = unsafe {
                *errno_slot() = 0;
                libc::readdir(stream)
            };
            if entry.is_null() {
                // SAFETY: reading the thread-local errno.
                if unsafe { *errno_slot() } != 0 {
                    outcome = Err(Fault::Unavailable);
                }
                break;
            }
            // SAFETY: readdir returned a valid entry with a NUL-terminated name.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                scan.count += 1;
                scan.exact |= name == target;
            }
        }
        // SAFETY: closes the stream and the descriptor it owns.
        unsafe { libc::closedir(stream) };
        outcome.map(|()| scan)
    }

    fn read_chunk(file: &File, buf: &mut [u8], offset: u64) -> Result<usize, Fault> {
        loop {
            match file.read_at(buf, offset) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(Fault::Unavailable),
            }
        }
    }

    /// Visit the rows in the first `len` bytes (the caller's snapshot) in bounded chunks.
    /// Rejects a blank row, a row over `max_line`, more than `max_rows`, a missing final line
    /// feed and any shrink (a short read, or a file shorter than the snapshot afterwards).
    /// Returns the row count.
    fn for_each_row(
        file: &File,
        len: u64,
        source: Source,
        f: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
    ) -> Result<usize, Fault> {
        let (max_line, max_rows) = (source.max_line(), source.max_rows());
        let mut buf = [0u8; 8192];
        let mut line: Vec<u8> = Vec::new();
        let (mut offset, mut rows) = (0u64, 0usize);
        while offset < len {
            let want = usize::try_from((len - offset).min(buf.len() as u64)).unwrap_or(buf.len());
            let n = read_chunk(file, &mut buf[..want], offset)?;
            if n == 0 {
                return Err(Fault::Corrupt);
            }
            offset += n as u64;
            for &byte in &buf[..n] {
                if byte == b'\n' {
                    if line.is_empty() {
                        return Err(Fault::Corrupt);
                    }
                    rows += 1;
                    if rows > max_rows {
                        return Err(Fault::TooLarge);
                    }
                    f(&line)?;
                    line.clear();
                } else {
                    if line.len() >= max_line {
                        return Err(Fault::TooLarge);
                    }
                    line.push(byte);
                }
            }
        }
        if !line.is_empty() {
            return Err(Fault::Corrupt);
        }
        match file.metadata() {
            Ok(meta) if meta.len() >= len => Ok(rows),
            Ok(_) => Err(Fault::Corrupt),
            Err(_) => Err(Fault::Unavailable),
        }
    }

    pub(super) fn read_rows_in(
        data_dir: &Path,
        source: Source,
        key: &str,
        f: &mut dyn FnMut(&[u8]) -> Result<(), Fault>,
    ) -> Result<(), Fault> {
        if !valid_key(key) {
            return Err(Fault::Unsafe);
        }
        let Some(data) = open_dir_chain(data_dir, false)? else {
            return Ok(());
        };
        check_dir(&data, None, Policy::Stock)?;
        let Some(dir) = open_subdir(&data, source.dir(), false, source.policy())? else {
            return Ok(());
        };
        let name = cname(format!("{key}.jsonl").as_bytes())?;
        // The shared lock only brackets open + length snapshot: appends are single writes
        // under the exclusive lock, so the snapshot ends on a row boundary.
        let snapshot = {
            let _lock = match source {
                Source::Trace => Some(DirLock::acquire(&dir, false)?),
                Source::Usage => None,
            };
            // Trace names are matched byte-exactly; a case-folded alias is a refusal.
            let exact = match source {
                Source::Trace => {
                    let scan = scan_entries(&dir, name.to_bytes(), TRACE_MAX_FILES)?;
                    if scan.count > TRACE_MAX_FILES {
                        return Err(Fault::Unsafe);
                    }
                    scan.exact
                }
                Source::Usage => true,
            };
            let file = match openat(&dir, &name, libc::O_RDONLY, 0) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(classify(&e)),
            };
            if !exact {
                return Err(Fault::Unsafe);
            }
            check_file(&file, &data, source.policy())?;
            let len = file.metadata().map_err(|_| Fault::Unavailable)?.len();
            (file, len)
        };
        let (file, len) = snapshot;
        if len > source.max_bytes() {
            return Err(Fault::TooLarge);
        }
        for_each_row(&file, len, source, f).map(|_| ())
    }

    pub(super) fn append_trace_in(
        data_dir: &Path,
        key: &str,
        line: &[u8],
        valid: &dyn Fn(&[u8]) -> bool,
    ) -> Result<(), Fault> {
        if !valid_key(key) {
            return Err(Fault::Unsafe);
        }
        if line.is_empty() || line.len() > TRACE_MAX_LINE || line.contains(&b'\n') {
            return Err(Fault::Corrupt);
        }
        // Nothing blocks: a concurrent writer (this process or another) holds the nonblocking
        // directory lock and this record is skipped with `Busy`.
        let data = open_dir_chain(data_dir, true)?.ok_or(Fault::Unavailable)?;
        check_dir(&data, None, Policy::Stock)?;
        let dir = open_subdir(&data, Source::Trace.dir(), true, Policy::Private)?
            .ok_or(Fault::Unavailable)?;
        let _lock = DirLock::acquire(&dir, true)?;
        let name = cname(format!("{key}.jsonl").as_bytes())?;
        // Byte-exact identity: a case-insensitive filesystem would otherwise open another
        // session's record for this name. New records keep the requested name.
        let scan = scan_entries(&dir, name.to_bytes(), TRACE_MAX_FILES)?;
        if scan.count > TRACE_MAX_FILES {
            return Err(if scan.exact {
                Fault::Unsafe
            } else {
                Fault::Full
            });
        }
        let (file, created) = if scan.exact {
            let file =
                openat(&dir, &name, libc::O_RDWR | libc::O_APPEND, 0).map_err(|e| classify(&e))?;
            (file, false)
        } else {
            if scan.count >= TRACE_MAX_FILES {
                return Err(Fault::Full);
            }
            let file = openat(
                &dir,
                &name,
                libc::O_RDWR | libc::O_APPEND | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    Fault::Unsafe
                } else {
                    classify(&e)
                }
            })?;
            (file, true)
        };
        let result = (|| {
            check_file(&file, &data, Policy::Private)?;
            let len = file.metadata().map_err(|_| Fault::Unavailable)?.len();
            if len > TRACE_MAX_BYTES {
                return Err(Fault::Full);
            }
            let rows = for_each_row(&file, len, Source::Trace, &mut |row| {
                if valid(row) {
                    Ok(())
                } else {
                    Err(Fault::Corrupt)
                }
            })?;
            if rows >= TRACE_MAX_ROWS || len + line.len() as u64 + 1 > TRACE_MAX_BYTES {
                return Err(Fault::Full);
            }
            let mut row = Vec::with_capacity(line.len() + 1);
            row.extend_from_slice(line);
            row.push(b'\n');
            let mut sink = &file;
            if sink.write_all(&row).is_err() {
                // Restore the length we measured under the lock; the old bytes are untouched.
                let _ = file.set_len(len);
                return Err(Fault::Unavailable);
            }
            Ok(())
        })();
        if result.is_err() && created {
            // Only the entry this call exclusively created, still under the directory lock.
            // SAFETY: the directory descriptor and NUL-terminated name are valid.
            unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
        }
        result
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    fn any(_: &[u8]) -> bool {
        true
    }

    fn store() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        // macOS temp roots sit behind symlinks (`/var` -> `/private/var`); the store refuses those.
        let data = tmp.path().canonicalize().unwrap().join("data");
        (tmp, data)
    }

    fn rows(data: &std::path::Path, source: Source, key: &str) -> Result<Vec<Vec<u8>>, Fault> {
        let mut out = Vec::new();
        read_rows_in(data, source, key, &mut |r| {
            out.push(r.to_vec());
            Ok(())
        })?;
        Ok(out)
    }

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_key_is_checked_exactly_never_rewritten() {
        assert!(valid_key("abc-DEF_09"));
        assert!(valid_key(&"a".repeat(128)));
        for bad in ["", "a/b", "a.b", "..", "é", "a b", "a\n"] {
            assert!(!valid_key(bad), "{bad:?}");
        }
        assert!(!valid_key(&"a".repeat(129)));
    }

    #[test]
    fn append_creates_private_dirs_and_reads_back_in_order() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", br#"{"a":1}"#, &any).unwrap();
        append_trace_in(&data, "s1", br#"{"a":2}"#, &any).unwrap();
        assert_eq!(mode(&data.join("traces")), 0o700);
        assert_eq!(mode(&data.join("traces/s1.jsonl")), 0o600);
        let got = rows(&data, Source::Trace, "s1").unwrap();
        assert_eq!(got, vec![br#"{"a":1}"#.to_vec(), br#"{"a":2}"#.to_vec()]);
    }

    #[test]
    fn a_missing_source_is_empty_and_creates_nothing() {
        let (_tmp, data) = store();
        assert!(rows(&data, Source::Trace, "s1").unwrap().is_empty());
        assert!(rows(&data, Source::Usage, "s1").unwrap().is_empty());
        assert!(!data.exists());
    }

    #[test]
    fn the_row_cap_refuses_the_next_row_and_keeps_the_bytes() {
        let (_tmp, data) = store();
        for _ in 0..TRACE_MAX_ROWS {
            append_trace_in(&data, "s1", b"{}", &any).unwrap();
        }
        let path = data.join("traces/s1.jsonl");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(append_trace_in(&data, "s1", b"{}", &any), Err(Fault::Full));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn the_byte_cap_refuses_the_row_that_would_cross_it() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let path = data.join("traces/s1.jsonl");
        let full_row = TRACE_MAX_LINE + 1;
        let full_rows = TRACE_MAX_BYTES as usize / full_row - 1;
        // Leave exactly one maximal row of room: full rows, then one short filler row.
        let filler = TRACE_MAX_BYTES as usize - (full_rows + 1) * full_row;
        assert!((2..full_row).contains(&filler), "{filler}");
        let mut seed = Vec::new();
        for _ in 0..full_rows {
            seed.extend(vec![b'x'; TRACE_MAX_LINE]);
            seed.push(b'\n');
        }
        seed.extend(vec![b'z'; filler - 1]);
        seed.push(b'\n');
        assert_eq!(seed.len() + full_row, TRACE_MAX_BYTES as usize);
        // The row cap is not what is exercised: prefill, final append and refusal stay below it.
        assert!(full_rows + 3 < TRACE_MAX_ROWS);
        std::fs::write(&path, &seed).unwrap();
        // The final append lands exactly on the byte cap and is permitted.
        let line = vec![b'y'; TRACE_MAX_LINE];
        append_trace_in(&data, "s1", &line, &any).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(before.len() as u64, TRACE_MAX_BYTES);
        // Any further row would cross the byte cap and is refused with the bytes preserved.
        assert_eq!(append_trace_in(&data, "s1", b"y", &any), Err(Fault::Full));
        assert_eq!(append_trace_in(&data, "s1", &line, &any), Err(Fault::Full));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_long_row_is_refused_on_write_and_read() {
        let (_tmp, data) = store();
        let line = vec![b'x'; TRACE_MAX_LINE + 1];
        assert_eq!(
            append_trace_in(&data, "s1", &line, &any),
            Err(Fault::Corrupt)
        );
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let path = data.join("traces/s1.jsonl");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend(vec![b'x'; TRACE_MAX_LINE + 1]);
        bytes.push(b'\n');
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::TooLarge));
    }

    #[test]
    fn the_file_cap_refuses_a_new_session_but_not_an_existing_one() {
        let (_tmp, data) = store();
        for i in 0..TRACE_MAX_FILES {
            append_trace_in(&data, &format!("s{i}"), b"{}", &any).unwrap();
        }
        assert_eq!(
            append_trace_in(&data, "extra", b"{}", &any),
            Err(Fault::Full)
        );
        assert!(!data.join("traces/extra.jsonl").exists());
        append_trace_in(&data, "s0", b"{}", &any).unwrap();
    }

    #[test]
    fn a_torn_or_blank_row_is_never_extended_or_repaired() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let path = data.join("traces/s1.jsonl");
        for tail in [&b"{"[..], &b"\n"[..]] {
            let mut bytes = std::fs::read(&path).unwrap();
            let clean = bytes.len();
            bytes.extend_from_slice(tail);
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(
                append_trace_in(&data, "s1", b"{}", &any),
                Err(Fault::Corrupt)
            );
            assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::Corrupt));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            std::fs::write(&path, &bytes[..clean]).unwrap();
        }
    }

    #[test]
    fn an_existing_row_the_schema_rejects_blocks_the_append() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let strict = |row: &[u8]| row == b"{\"ok\":1}";
        assert_eq!(
            append_trace_in(&data, "s1", b"{\"ok\":1}", &strict),
            Err(Fault::Corrupt)
        );
    }

    #[test]
    fn unsafe_objects_are_refused_and_never_repaired() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let dir = data.join("traces");
        let file = dir.join("s1.jsonl");

        // Group/other-readable file: refused, mode untouched.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            append_trace_in(&data, "s1", b"{}", &any),
            Err(Fault::Unsafe)
        );
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::Unsafe));
        assert_eq!(mode(&file), 0o644);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Hard-linked file.
        std::fs::hard_link(&file, data.join("alias")).unwrap();
        assert_eq!(
            append_trace_in(&data, "s1", b"{}", &any),
            Err(Fault::Unsafe)
        );
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::Unsafe));
        std::fs::remove_file(data.join("alias")).unwrap();

        // Symlinked file.
        std::fs::write(data.join("target"), b"{}\n").unwrap();
        symlink(data.join("target"), dir.join("s2.jsonl")).unwrap();
        assert_eq!(
            append_trace_in(&data, "s2", b"{}", &any),
            Err(Fault::Unsafe)
        );
        assert_eq!(rows(&data, Source::Trace, "s2"), Err(Fault::Unsafe));

        // Trace directory open to others.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            append_trace_in(&data, "s1", b"{}", &any),
            Err(Fault::Unsafe)
        );
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::Unsafe));
        assert_eq!(mode(&dir), 0o755);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(rows(&data, Source::Trace, "s1").unwrap().len(), 1);
    }

    #[test]
    fn a_symlinked_data_directory_component_is_refused() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let alias = data.parent().unwrap().join("alias");
        symlink(&data, &alias).unwrap();
        assert_eq!(rows(&alias, Source::Trace, "s1"), Err(Fault::Unsafe));
        assert_eq!(
            append_trace_in(&alias, "s1", b"{}", &any),
            Err(Fault::Unsafe)
        );
    }

    #[test]
    fn a_non_regular_source_is_refused_without_blocking() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let fifo = data.join("traces/s2.jsonl");
        let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert_eq!(rows(&data, Source::Trace, "s2"), Err(Fault::Unsafe));
        assert_eq!(
            append_trace_in(&data, "s2", b"{}", &any),
            Err(Fault::Unsafe)
        );
    }

    #[test]
    fn the_stock_usage_modes_are_accepted_and_wider_ones_are_not() {
        let (_tmp, data) = store();
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        let usage = data.join("usage");
        std::fs::create_dir(&usage).unwrap();
        std::fs::set_permissions(&usage, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = usage.join("s1.jsonl");
        std::fs::write(&file, b"{}\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(rows(&data, Source::Usage, "s1").unwrap().len(), 1);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(rows(&data, Source::Usage, "s1"), Err(Fault::Unsafe));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&usage, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(rows(&data, Source::Usage, "s1"), Err(Fault::Unsafe));
    }

    #[test]
    fn a_busy_directory_lock_is_reported_and_released() {
        use std::os::unix::io::AsRawFd;
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let holder = std::fs::File::open(data.join("traces")).unwrap();
        // SAFETY: valid descriptor owned by `holder`.
        assert_eq!(
            unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert_eq!(append_trace_in(&data, "s1", b"{}", &any), Err(Fault::Busy));
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::Busy));
        release_test_lock(holder);
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        assert_eq!(rows(&data, Source::Trace, "s1").unwrap().len(), 2);
    }

    #[test]
    fn a_source_over_its_byte_cap_is_refused() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let file = data.join("traces/s1.jsonl");
        let f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.set_len(TRACE_MAX_BYTES + 1).unwrap();
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::TooLarge));
        assert_eq!(append_trace_in(&data, "s1", b"{}", &any), Err(Fault::Full));
    }

    #[test]
    fn exact_modes_refuse_executable_usage_and_loose_or_wrong_trace_objects() {
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let dir = data.join("traces");
        let file = dir.join("s1.jsonl");
        // A tighter-than-private file or directory is not the private shape either.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::Unsafe));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(rows(&data, Source::Trace, "s1"), Err(Fault::Unsafe));
        assert_eq!(
            append_trace_in(&data, "s1", b"{}", &any),
            Err(Fault::Unsafe)
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(rows(&data, Source::Trace, "s1").unwrap().len(), 1);

        // A usage file never needs an execute bit.
        let usage = data.join("usage");
        std::fs::create_dir(&usage).unwrap();
        std::fs::set_permissions(&usage, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ledger = usage.join("s1.jsonl");
        std::fs::write(&ledger, b"{}\n").unwrap();
        for bad in [0o755, 0o700, 0o4644] {
            std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(bad)).unwrap();
            assert_eq!(
                rows(&data, Source::Usage, "s1"),
                Err(Fault::Unsafe),
                "{bad:o}"
            );
        }
        for ok in [0o644, 0o600, 0o640, 0o400] {
            std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(ok)).unwrap();
            assert_eq!(rows(&data, Source::Usage, "s1").unwrap().len(), 1, "{ok:o}");
        }
    }

    #[test]
    fn the_store_lock_never_waits_even_inside_one_process() {
        use std::os::unix::io::AsRawFd;
        let (_tmp, data) = store();
        append_trace_in(&data, "s1", b"{}", &any).unwrap();
        let holder = std::fs::File::open(data.join("traces")).unwrap();
        // SAFETY: valid descriptor owned by `holder`.
        assert_eq!(
            unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        // Appends from several threads all return at once with Busy; none queues.
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|_| s.spawn(|| append_trace_in(&data, "s1", b"{}", &any)))
                .collect();
            for handle in handles {
                assert_eq!(handle.join().unwrap(), Err(Fault::Busy));
            }
        });
        release_test_lock(holder);
        assert_eq!(rows(&data, Source::Trace, "s1").unwrap().len(), 1);
    }

    /// Release a test-owned directory `flock` explicitly. Closing the descriptor is not
    /// enough: a descriptor inherited across a concurrent fork/exec elsewhere in the test
    /// process keeps the open file description, and so the lock, alive.
    fn release_test_lock(holder: std::fs::File) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: valid descriptor owned by `holder` until it is dropped below.
        assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_UN) }, 0);
        drop(holder);
    }

    fn name(s: &str) -> &std::ffi::OsStr {
        std::ffi::OsStr::new(s)
    }

    fn open_dir(path: &std::path::Path) -> std::fs::File {
        std::fs::File::open(path).unwrap()
    }

    fn private_dir(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn reserved_store_names_are_refused_in_the_data_dir_even_when_missing() {
        let (_tmp, data) = store();
        private_dir(&data);
        let parent = open_dir(&data);
        for reserved in ["usage", "traces", "Usage", "TRACES"] {
            assert_eq!(
                imp::check_export_location_in(&data, &parent, name(reserved)),
                Err(imp::EXPORT_OVERLAP),
                "{reserved}"
            );
        }
        assert_eq!(
            imp::check_export_location_in(&data, &parent, name("out.json")),
            Ok(())
        );
        for bad in ["", ".", "..", "a/b"] {
            assert_eq!(
                imp::check_export_location_in(&data, &parent, name(bad)),
                Err(imp::EXPORT_NAME),
                "{bad:?}"
            );
        }
        // The same names are ordinary in a data subdirectory that is no store.
        private_dir(&data.join("exports"));
        let exports = open_dir(&data.join("exports"));
        assert_eq!(
            imp::check_export_location_in(&data, &exports, name("usage")),
            Ok(())
        );
    }

    #[test]
    fn a_store_directory_or_anything_below_or_aliasing_it_is_refused() {
        let (_tmp, data) = store();
        private_dir(&data.join("usage/nested"));
        private_dir(&data.join("traces"));
        let alias = data.parent().unwrap().join("alias");
        symlink(data.join("traces"), &alias).unwrap();
        for parent in [
            data.join("usage"),
            data.join("usage/nested"),
            data.join("traces"),
            alias,
        ] {
            assert_eq!(
                imp::check_export_location_in(&data, &open_dir(&parent), name("out.json")),
                Err(imp::EXPORT_OVERLAP),
                "{parent:?}"
            );
        }
        // A different directory on the same mount is disjoint; a missing data dir has no stores.
        let other = tempfile::tempdir().unwrap();
        assert_eq!(
            imp::check_export_location_in(&data, &open_dir(other.path()), name("out.json")),
            Ok(())
        );
        let missing = data.parent().unwrap().join("nope");
        assert_eq!(
            imp::check_export_location_in(&missing, &open_dir(&data.join("usage")), name("x")),
            Ok(())
        );
    }

    #[test]
    fn an_export_temp_must_be_exactly_private_regular_and_unlinked() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t");
        let file = std::fs::File::create(&path).unwrap();
        for bad in [0o640, 0o644, 0o700, 0o400, 0o4600] {
            file.set_permissions(std::fs::Permissions::from_mode(bad))
                .unwrap();
            assert_eq!(
                imp::check_export_file(&file),
                Err(imp::EXPORT_FILE),
                "{bad:o}"
            );
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert_eq!(imp::check_export_file(&file), Ok(()));
        std::fs::hard_link(&path, tmp.path().join("alias")).unwrap();
        assert_eq!(imp::check_export_file(&file), Err(imp::EXPORT_FILE));
        assert_eq!(
            imp::check_export_file(&open_dir(tmp.path())),
            Err(imp::EXPORT_FILE)
        );
    }

    /// A named-user ACL entry with an empty mask leaves the mode at `0600`, so only the ACL
    /// check can refuse it. Skipped where the filesystem has no POSIX ACLs.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_posix_acl_on_the_export_temp_is_extended_authority() {
        use std::os::unix::io::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(tmp.path().join("t")).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 6u16, u32::MAX),
            (2, 4, 65534),
            (4, 0, u32::MAX),
            (0x10, 0, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        // SAFETY: valid descriptor, name and buffer for the call.
        let set = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                c"system.posix_acl_access".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        if set != 0 {
            return;
        }
        assert_eq!(imp::check_export_file(&file), Err(imp::EXPORT_FILE));
    }
}
